use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::time::Duration;

use gobby_core::bootstrap::{read_files_home_view_at, DatastoreMode};
use reqwest::Method;
use serde_json::{json, Value};

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::CommandError;

pub(super) const NODE_REFUSAL: &str =
    "workspace and pane verbs do not run on a node; they would act on the hub host's panes";

const GROUP: Click<'static> = Click {
    command: "workspaces",
    usage: "Usage: gobby workspaces [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = "\n  Manage the daemon's workspaces.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  create         Return the workspace named NAME, creating it on first use.\n  delete         Close WORKSPACE and kill the terminals it owns.\n  list           List a node's workspaces.\n  rebalance-tab  Rebalance TAB without replacing panes or their terminal...\n  show           Show WORKSPACE with its tabs and panes.\n";

const NODE: ValueOption = ValueOption {
    long: "--node",
    short: None,
};
const DIMENSIONS: &[ValueOption] = &[
    ValueOption {
        long: "--columns",
        short: None,
    },
    ValueOption {
        long: "--rows",
        short: None,
    },
    NODE,
];
const MIN_COLUMNS: i64 = 80;
const MIN_ROWS: i64 = 12;

#[derive(Clone, Copy)]
enum Verb {
    List,
    Show,
    Create,
    Delete,
    Rebalance,
}

impl Verb {
    fn tool(self) -> &'static str {
        match self {
            Self::List => "list_workspaces",
            Self::Show => "get_workspace",
            Self::Create => "create_workspace",
            Self::Delete => "close_workspace",
            Self::Rebalance => "rebalance_tab",
        }
    }
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, body, as_json) = match parse(arguments) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    let timeout = Duration::from_secs(if matches!(verb, Verb::Delete) { 60 } else { 30 });
    let result = call_tool(context, verb.tool(), &body, timeout).await;
    match result.and_then(|payload| render(verb, &payload, as_json)) {
        Ok(stdout) => OperatorOutput {
            stdout,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn parse(arguments: &[String]) -> Result<(Verb, Value, bool), OperatorOutput> {
    let (leaf, rest) = GROUP.subcommand(arguments, GROUP_HELP)?;
    let (verb, positional, summary) = match leaf {
        "list" => (Verb::List, None, "List a node's workspaces."),
        "show" => (
            Verb::Show,
            Some("WORKSPACE"),
            "Show WORKSPACE with its tabs and panes.",
        ),
        "create" => (
            Verb::Create,
            Some("NAME"),
            "Return the workspace named NAME, creating it on first use.",
        ),
        "delete" => (
            Verb::Delete,
            Some("WORKSPACE"),
            "Close WORKSPACE and kill the terminals it owns.",
        ),
        "rebalance-tab" => (
            Verb::Rebalance,
            Some("TAB"),
            "Rebalance TAB without replacing panes or their terminal processes.",
        ),
        _ => return Err(GROUP.unknown_command(leaf)),
    };
    let command = format!("workspaces {leaf}");
    let syntax = positional.map_or_else(String::new, |name| format!(" {name}"));
    let usage = format!("Usage: gobby {command} [OPTIONS]{syntax}\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let rebalance = matches!(verb, Verb::Rebalance);
    let options = if rebalance { DIMENSIONS } else { &[NODE] };
    let parsed = click.parse(rest, &["--json"], options)?;
    if parsed.has("--help") {
        let help = if rebalance {
            format!("\n  {summary}\n\nOptions:\n  --columns INTEGER RANGE  Tab viewport width in cells; 80 keeps every pane in\n                           one column  [default: 80; x>=80]\n  --rows INTEGER RANGE     Tab viewport height in cells  [x>=12; required]\n  --node TEXT              Node ref, id, hostname, or label\n  --json                   Output as JSON\n  --help                   Show this message and exit.\n")
        } else {
            format!("\n  {summary}\n\nOptions:\n  --node TEXT  Node ref (a number), id, hostname, or label\n  --json       Output as JSON\n  --help       Show this message and exit.\n")
        };
        return Err(click.help(&help));
    }
    let dimensions = if rebalance {
        let columns = parsed.value("--columns").map_or(Ok(MIN_COLUMNS), |value| {
            dimension(&click, "--columns", value, MIN_COLUMNS)
        })?;
        let rows = parsed
            .value("--rows")
            .ok_or_else(|| click.usage_error("Missing option '--rows'."))?;
        Some((columns, dimension(&click, "--rows", rows, MIN_ROWS)?))
    } else {
        None
    };
    click.exact_positions(&parsed.positions, positional.as_slice())?;

    let reference = parsed.positions.first().copied();
    let node = match verb {
        Verb::Show | Verb::Delete | Verb::Rebalance => {
            node_for(reference.unwrap_or_default(), parsed.value("--node"))
        }
        Verb::List | Verb::Create => parsed.value("--node"),
    };
    let mut body = match verb {
        Verb::List => json!({}),
        Verb::Show | Verb::Delete => json!({"workspace": reference}),
        Verb::Create => json!({"name": reference}),
        Verb::Rebalance => json!({"tab": reference}),
    };
    if let Some((columns, rows)) = dimensions {
        body["columns"] = json!(columns);
        body["rows"] = json!(rows);
    }
    if let Some(node) = node {
        body["node"] = json!(node);
    }
    Ok((verb, body, parsed.has("--json")))
}

fn dimension(
    click: &Click<'_>,
    option: &str,
    raw: &str,
    minimum: i64,
) -> Result<i64, OperatorOutput> {
    let value = raw.trim().parse::<i64>().map_err(|_| {
        click.usage_error(&format!(
            "Invalid value for '{option}': {} is not a valid integer.",
            python_repr(raw)
        ))
    })?;
    if value < minimum {
        return Err(click.usage_error(&format!(
            "Invalid value for '{option}': {value} is not in the range x>={minimum}."
        )));
    }
    Ok(value)
}

pub(super) fn node_for<'a>(reference: &str, node: Option<&'a str>) -> Option<&'a str> {
    match reference.trim().split_once(':') {
        Some((prefix, _))
            if !prefix.is_empty() && prefix.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            None
        }
        _ => node,
    }
}

pub(super) async fn call_tool(
    context: &OperatorContext,
    name: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value, CommandError> {
    let bootstrap = read_files_home_view_at(&context.gobby_home.join("bootstrap.yaml"))
        .map_err(|error| CommandError::connection(format!("cannot read bootstrap: {error}")))?;
    if bootstrap.datastore_mode == DatastoreMode::Remote {
        return Err(CommandError {
            code: 1,
            message: NODE_REFUSAL.to_owned(),
        });
    }
    let mut outer = context
        .client()?
        .request_with_deadline(
            Method::POST,
            &["api", "mcp", "gobby-workspaces", "tools", name],
            &[],
            None,
            Some(body),
            timeout,
        )
        .await?
        .into_json()?;
    if !outer.is_object() {
        return Err(click_error(format!(
            "Invalid response from Gobby daemon for {name}: expected a JSON object"
        )));
    }
    let inner = outer.get("result").filter(|value| value.is_object());
    let payload = inner.unwrap_or(&outer);
    if payload.get("success").and_then(Value::as_bool) == Some(false) {
        let reason = payload
            .get("error")
            .and_then(Value::as_str)
            .filter(|reason| !reason.is_empty())
            .unwrap_or("No failure reason was provided");
        let mut detail = format!("Failed to {}: {reason}", name.replace('_', " "));
        if let Some(code) = payload
            .get("code")
            .and_then(Value::as_str)
            .filter(|code| !code.is_empty())
        {
            let _ = write!(detail, " ({code})");
        }
        return Err(click_error(detail));
    }
    if outer.get("success").and_then(Value::as_bool) != Some(true) {
        return Err(click_error(format!(
            "Invalid response from Gobby daemon for {name}: missing boolean 'success'"
        )));
    }
    if inner.is_some() {
        return Ok(outer["result"].take());
    }
    Ok(outer)
}

fn render(verb: Verb, payload: &Value, as_json: bool) -> Result<String, CommandError> {
    if as_json {
        let text = serde_json::to_string_pretty(payload)
            .map_err(|error| click_error(error.to_string()))?;
        return Ok(format!("{text}\n"));
    }
    match verb {
        Verb::List => {
            let workspaces: Vec<_> = rows(payload, "workspaces").collect();
            if workspaces.is_empty() {
                return Ok("No workspaces found.\n".into());
            }
            let mut text = format!(
                "Node {}: {} workspace(s)\n",
                display(&payload["node_ref"]),
                workspaces.len()
            );
            for workspace in workspaces {
                let _ = writeln!(
                    text,
                    "{}  {}  {}",
                    display(&workspace["ref"]),
                    display(&workspace["name"]),
                    display(&workspace["id"])
                );
            }
            Ok(text)
        }
        Verb::Show => show(payload),
        Verb::Create | Verb::Delete => {
            let workspace = row(payload, "workspace")?;
            let prefix = if matches!(verb, Verb::Delete) {
                "Closed workspace"
            } else {
                "Workspace"
            };
            Ok(format!(
                "{prefix} {}: {}\n",
                display(&workspace["ref"]),
                display(&workspace["name"])
            ))
        }
        Verb::Rebalance => Ok(format!(
            "Rebalanced tab {}\n",
            display(&row(payload, "tab")?["id"])
        )),
    }
}

fn show(payload: &Value) -> Result<String, CommandError> {
    let workspace = row(payload, "workspace")?;
    let reference = format!(
        "{}:{}",
        display(&workspace["node_ref"]),
        display(&workspace["ref"])
    );
    let mut text = format!("Workspace {reference}  {}\n", display(&workspace["name"]));
    let mut panes_by_tab: HashMap<&str, Vec<&Value>> = HashMap::new();
    for pane in rows(payload, "panes") {
        if let Some(tab_id) = pane["tab_id"].as_str() {
            panes_by_tab.entry(tab_id).or_default().push(pane);
        }
    }
    for tab in rows(payload, "tabs") {
        let tab_ref = format!("{reference}:{}", display(&tab["ref"]));
        let title = optional_label(&tab["title"]);
        let _ = writeln!(
            text,
            "{tab_ref}{title}  project {}",
            display(&tab["project_id"])
        );
        let panes = tab["id"].as_str().and_then(|id| panes_by_tab.get(id));
        for pane in panes.into_iter().flatten() {
            let terminal = pane["terminal_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .unwrap_or("spawning");
            let terminal = escape_terminal_text(terminal);
            let label = optional_label(&pane["label"]);
            let _ = writeln!(
                text,
                "  {tab_ref}:{}  {terminal}{label}",
                display(&pane["ref"])
            );
        }
    }
    Ok(text)
}

fn optional_label(value: &Value) -> String {
    value
        .as_str()
        .filter(|label| !label.is_empty())
        .map_or_else(String::new, |label| {
            format!("  {}", escape_terminal_text(label))
        })
}

pub(super) fn display(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => escape_terminal_text(text),
        Value::Null => Cow::Borrowed("None"),
        other => Cow::Owned(other.to_string()),
    }
}

pub(super) fn rows<'a>(payload: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    payload[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|value| value.is_object())
}

pub(super) fn row<'a>(payload: &'a Value, key: &str) -> Result<&'a Value, CommandError> {
    payload
        .get(key)
        .filter(|value| value.is_object())
        .ok_or_else(|| click_error(format!("Gobby daemon returned no {key}")))
}

pub(super) fn click_error(message: String) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Error: {}", escape_terminal_text(&message)),
    }
}
