use std::fmt::Write as _;
use std::time::Duration;

use serde_json::{json, Value};

use super::click::{Arguments, Click, ValueOption};
use super::operator::{escape_terminal_multiline, escape_terminal_text, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::workspaces::{call_tool, click_error, display, node_for, row, rows};
use super::CommandError;

const GROUP: Click<'static> = Click {
    command: "panes",
    usage: "Usage: gobby panes [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = "\n  Arrange workspace panes and drive their terminals.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  close   Close PANE and kill the terminal it owns.\n  move    Move PANE into another tab, beside the pane a direction names.\n  read    Read the last lines of PANE's screen.\n  rename  Rename what REF names; omit NAME to clear a tab title or pane...\n  send    Type TEXT into PANE, or press it as a key with --key.\n  split   Split PANE, opening a shell or adopting a terminal.\n  swap    Swap PANE and OTHER in their tab.\n  wait    Wait until PANE's screen matches the PATTERN regex.\n";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const SPAWN_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_WAIT_SECONDS: f64 = 300.0;
const DIRECTIONS: [(&str, &str, bool); 4] = [
    ("--right", "horizontal", false),
    ("--left", "horizontal", true),
    ("--above", "vertical", true),
    ("--below", "vertical", false),
];

#[derive(Clone, Copy)]
enum Verb {
    Close,
    Move,
    Read,
    Rename,
    Send,
    Split,
    Swap,
    Wait,
}

struct Request<'a> {
    verb: Verb,
    tool: &'static str,
    body: Value,
    timeout: Duration,
    swap_with: Option<&'a str>,
    json: bool,
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let request = match parse(arguments) {
        Ok(request) => request,
        Err(output) => return output,
    };
    match execute(&request, context).await {
        Ok(stdout) => OperatorOutput {
            stdout,
            ..OperatorOutput::default()
        },
        Err(error) => OperatorOutput::from_error(error),
    }
}

fn parse(arguments: &[String]) -> Result<Request<'_>, OperatorOutput> {
    let (leaf, rest) = GROUP.subcommand(arguments, GROUP_HELP)?;
    let (verb, syntax, positions, summary, switches, options): (_, _, &[_], _, &[_], &[_]) =
        match leaf {
            "close" => (
                Verb::Close,
                "PANE",
                &["PANE"],
                "Close PANE and kill the terminal it owns.",
                &[],
                &[],
            ),
            "move" => (
                Verb::Move,
                "PANE",
                &["PANE"],
                "Move PANE into another tab, beside the pane a direction names.",
                &[],
                &["--tab", "--right", "--left", "--above", "--below"],
            ),
            "read" => (
                Verb::Read,
                "PANE",
                &["PANE"],
                "Read the last lines of PANE's screen.",
                &[],
                &["--lines"],
            ),
            "rename" => (
                Verb::Rename,
                "REF [NAME]",
                &["REF"],
                "Rename what REF names; omit NAME to clear a tab title or pane label.",
                &[],
                &[],
            ),
            "send" => (
                Verb::Send,
                "PANE TEXT",
                &["PANE", "TEXT"],
                "Type TEXT into PANE, or press it as a key with --key.",
                &["--submit", "--key"],
                &["--idempotency-key"],
            ),
            "split" => (
                Verb::Split,
                "PANE",
                &["PANE"],
                "Split PANE, opening a shell or adopting a terminal.",
                &["--right", "--left", "--above", "--below"],
                &["--terminal"],
            ),
            "swap" => (
                Verb::Swap,
                "PANE OTHER",
                &["PANE", "OTHER"],
                "Swap PANE and OTHER in their tab.",
                &[],
                &[],
            ),
            "wait" => (
                Verb::Wait,
                "PANE PATTERN",
                &["PANE", "PATTERN"],
                "Wait until PANE's screen matches the PATTERN regex.",
                &[],
                &["--timeout", "--poll-interval"],
            ),
            _ => return Err(GROUP.unknown_command(leaf)),
        };
    let command = format!("panes {leaf}");
    let usage = format!("Usage: gobby {command} [OPTIONS] {syntax}\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let values: Vec<_> = options
        .iter()
        .copied()
        .chain(["--node"])
        .map(|long| ValueOption { long, short: None })
        .collect();
    let switches: Vec<_> = switches.iter().copied().chain(["--json"]).collect();
    let args = click.parse(rest, &switches, &values)?;
    if args.has("--help") {
        return Err(click.help(&leaf_help(verb, summary)));
    }
    let positions = if matches!(verb, Verb::Rename) && args.positions.len() > 1 {
        &["REF", "NAME"][..]
    } else {
        positions
    };
    click.exact_positions(&args.positions, positions)?;
    parse_request(verb, &click, &args)
}

fn leaf_help(verb: Verb, summary: &str) -> String {
    let options: &[(&str, &str)] = match verb {
        Verb::Move => &[
            ("--tab TEXT", "Destination tab ref or id  [required]"),
            ("--right TEXT", "Place PANE right of this pane"),
            ("--left TEXT", "Place PANE left of this pane"),
            ("--above TEXT", "Place PANE above this pane"),
            ("--below TEXT", "Place PANE below this pane"),
        ],
        Verb::Read => &[("--lines INTEGER", "Screen lines to return (default 50)")],
        Verb::Send => &[
            ("--submit", "Press Enter after the text"),
            ("--key", "Send TEXT as a key name (enter, c-c)"),
            ("--idempotency-key TEXT", "Reuse to retry a write safely"),
        ],
        Verb::Split => &[
            ("--right", "Open the new pane to the right"),
            ("--left", "Open the new pane to the left"),
            ("--above", "Open the new pane above"),
            ("--below", "Open the new pane below"),
            (
                "--terminal TEXT",
                "Adopt this live terminal instead of spawning",
            ),
        ],
        Verb::Wait => &[
            ("--timeout FLOAT", "Seconds to wait (capped at 300)"),
            ("--poll-interval FLOAT", "Seconds between reads"),
        ],
        _ => &[],
    };
    let common = [
        ("--node TEXT", "Node ref (a number), id, hostname, or label"),
        ("--json", "Output as JSON"),
        ("--help", "Show this message and exit."),
    ];
    let width = options
        .iter()
        .chain(&common)
        .map(|(name, _)| name.len())
        .max()
        .unwrap_or(0);
    let mut help = format!("\n  {summary}\n\nOptions:\n");
    for (name, description) in options.iter().chain(&common) {
        let _ = writeln!(help, "  {name:width$}  {description}");
    }
    help
}

fn parse_request<'a>(
    verb: Verb,
    click: &Click<'_>,
    args: &Arguments<'a>,
) -> Result<Request<'a>, OperatorOutput> {
    let pane = args.positions[0];
    let second = args.positions.get(1).copied();
    let node = node_for(pane, args.value("--node"));
    let mut timeout = DEFAULT_TIMEOUT;
    let mut swap_with = None;
    let (tool, mut body) = match verb {
        Verb::Close => {
            timeout = SPAWN_TIMEOUT;
            ("close_pane", json!({"pane": pane}))
        }
        Verb::Move => {
            let tab = args
                .value("--tab")
                .ok_or_else(|| click.usage_error("Missing option '--tab'."))?;
            let mut chosen = DIRECTIONS.into_iter().filter_map(|(flag, axis, first)| {
                args.value(flag).map(|beside| (axis, first, beside))
            });
            let direction = chosen.next();
            if chosen.next().is_some() {
                return Err(click.usage_error(
                    "panes move takes one direction: --right, --left, --above, or --below",
                ));
            }
            if let Some((_, true, beside)) = direction {
                swap_with = Some(beside);
            }
            (
                "move_pane",
                json!({"pane": pane, "tab": tab, "axis": direction.map(|(axis, _, _)| axis), "beside": direction.map(|(_, _, beside)| beside)}),
            )
        }
        Verb::Read => {
            let lines = optional_number::<i64>(click, args, "--lines", "integer")?;
            ("read_pane", json!({"pane": pane, "lines": lines}))
        }
        Verb::Rename => (
            "rename_workspace_item",
            json!({"ref": pane, "name": second}),
        ),
        Verb::Send => {
            let submit = args.has("--submit");
            let key = args.value("--idempotency-key");
            if args.has("--key") {
                if submit {
                    return Err(click.usage_error(
                        "panes send --key presses a key name; --submit applies to text",
                    ));
                }
                (
                    "send_pane_keys",
                    json!({"pane": pane, "keys": second, "literal": false, "idempotency_key": key}),
                )
            } else {
                (
                    "send_text",
                    json!({"pane": pane, "text": second, "submit": submit.then_some(true), "idempotency_key": key}),
                )
            }
        }
        Verb::Split => {
            let mut chosen = DIRECTIONS.into_iter().filter(|(flag, _, _)| args.has(flag));
            let error = || {
                click.usage_error(
                    "panes split takes exactly one of --right, --left, --above, --below",
                )
            };
            let (_, axis, first) = chosen.next().ok_or_else(error)?;
            if chosen.next().is_some() {
                return Err(error());
            }
            timeout = SPAWN_TIMEOUT;
            swap_with = first.then_some(pane);
            (
                "split_pane",
                json!({"pane": pane, "axis": axis, "terminal_id": args.value("--terminal")}),
            )
        }
        Verb::Swap => ("swap_panes", json!({"pane": pane, "other": second})),
        Verb::Wait => {
            let seconds = optional_float(click, args, "--timeout")?;
            let interval = optional_float(click, args, "--poll-interval")?;
            let wait = seconds
                .filter(|value| *value != 0.0)
                .unwrap_or(MAX_WAIT_SECONDS);
            timeout = DEFAULT_TIMEOUT + Duration::from_secs_f64(wait.clamp(0.0, MAX_WAIT_SECONDS));
            (
                "wait_for_pane_output",
                json!({"pane": pane, "pattern": second, "timeout_seconds": seconds, "poll_interval_seconds": interval}),
            )
        }
    };
    body["node"] = json!(node);
    body.as_object_mut()
        .expect("pane request object")
        .retain(|_, value| !value.is_null());
    Ok(Request {
        verb,
        tool,
        body,
        timeout,
        swap_with,
        json: args.has("--json"),
    })
}

fn optional_number<T: std::str::FromStr>(
    click: &Click<'_>,
    args: &Arguments<'_>,
    option: &str,
    kind: &str,
) -> Result<Option<T>, OperatorOutput> {
    args.value(option)
        .map(|value| {
            value
                .trim()
                .parse::<T>()
                .map_err(|_| invalid_number(click, option, value, kind))
        })
        .transpose()
}

fn optional_float(
    click: &Click<'_>,
    args: &Arguments<'_>,
    option: &str,
) -> Result<Option<f64>, OperatorOutput> {
    let value = optional_number::<f64>(click, args, option, "float")?;
    if let Some(raw) = args
        .value(option)
        .filter(|_| value.is_some_and(|value| !value.is_finite()))
    {
        return Err(invalid_number(click, option, raw, "float"));
    }
    Ok(value)
}

fn invalid_number(click: &Click<'_>, option: &str, value: &str, kind: &str) -> OperatorOutput {
    click.usage_error(&format!(
        "Invalid value for '{option}': {} is not a valid {kind}.",
        python_repr(value)
    ))
}

async fn execute(request: &Request<'_>, context: &OperatorContext) -> Result<String, CommandError> {
    let mut result = call_tool(context, request.tool, &request.body, request.timeout).await?;
    if matches!(request.verb, Verb::Split) && rows(&result, "panes").next().is_none() {
        return Err(click_error(
            "Gobby daemon returned no pane for the split".into(),
        ));
    }
    if let Some(other) = request.swap_with {
        let pane_id = rows(&result, "panes")
            .next()
            .and_then(|pane| pane["id"].as_str())
            .ok_or_else(|| {
                let operation = if matches!(request.verb, Verb::Split) {
                    "split"
                } else {
                    "move"
                };
                click_error(format!("Gobby daemon returned no pane for the {operation}"))
            })?;
        let mut swap = json!({"pane": pane_id, "other": other});
        if let Some(node) = request.body.get("node") {
            swap["node"] = node.clone();
        }
        let swapped = call_tool(context, "swap_panes", &swap, DEFAULT_TIMEOUT).await?;
        let tab = row(&swapped, "tab")?;
        result["tabs"] = Value::Array(
            rows(&result, "tabs")
                .map(|original| {
                    if original["id"] == tab["id"] {
                        tab.clone()
                    } else {
                        original.clone()
                    }
                })
                .collect(),
        );
    }
    if request.json {
        let json = serde_json::to_string_pretty(&result)
            .map_err(|error| click_error(error.to_string()))?;
        return Ok(format!("{json}\n"));
    }
    render(request, &result)
}

fn render(request: &Request<'_>, result: &Value) -> Result<String, CommandError> {
    let mut text = String::new();
    match request.verb {
        Verb::Close => {
            for (key, label) in [("removed_panes", "pane"), ("removed_tabs", "empty tab")] {
                for item in rows(result, key) {
                    let _ = writeln!(text, "Closed {label} {}", display(&item["ref"]));
                }
            }
        }
        Verb::Move => {
            for pane in rows(result, "panes") {
                let _ = writeln!(
                    text,
                    "Moved pane {} into tab {}",
                    display(&pane["ref"]),
                    display(&request.body["tab"])
                );
            }
        }
        Verb::Read => {
            append_screen(&mut text, result);
            if result["truncated"].as_bool() == Some(true) {
                let _ = writeln!(
                    text,
                    "(truncated, dropped {} bytes)",
                    display(&result["dropped_bytes"])
                );
            }
        }
        Verb::Rename => {
            for (kind, field) in [("workspace", "name"), ("tab", "title"), ("pane", "label")] {
                if let Some(item) = result.get(kind).filter(|item| item.is_object()) {
                    let name = item[field]
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .unwrap_or("(cleared)");
                    let _ = writeln!(
                        text,
                        "Renamed {kind} {}: {}",
                        display(&item["ref"]),
                        escape_terminal_text(name)
                    );
                    break;
                }
            }
        }
        Verb::Send => {
            let state = if result["indeterminate"].as_bool() == Some(true) {
                "indeterminate"
            } else {
                "accepted"
            };
            let _ = write!(
                text,
                "Write {state} (idempotency key {})",
                display(&result["idempotency_key"])
            );
            if let Some(detail) = result["detail"].as_str().filter(|item| !item.is_empty()) {
                let _ = write!(text, ": {}", escape_terminal_text(detail));
            }
            text.push('\n');
        }
        Verb::Split => {
            let pane = rows(result, "panes")
                .next()
                .ok_or_else(|| click_error("Gobby daemon returned no pane for the split".into()))?;
            let _ = writeln!(
                text,
                "Pane {}  {}",
                display(&pane["ref"]),
                display(&pane["id"])
            );
        }
        Verb::Swap => {
            let tab = row(result, "tab")?;
            let _ = writeln!(
                text,
                "Swapped {} and {} in tab {}",
                display(&request.body["pane"]),
                display(&request.body["other"]),
                display(&tab["ref"])
            );
        }
        Verb::Wait => {
            let _ = writeln!(text, "Wait {}", display(&result["reason"]));
            if result["snapshot"].is_object() {
                append_screen(&mut text, &result["snapshot"]);
            }
        }
    }
    Ok(text)
}

fn append_screen(target: &mut String, snapshot: &Value) {
    match snapshot.get("text") {
        Some(Value::String(screen)) => target.push_str(&escape_terminal_multiline(screen)),
        Some(other) => target.push_str(&display(other)),
        None => {}
    }
    target.push('\n');
}
