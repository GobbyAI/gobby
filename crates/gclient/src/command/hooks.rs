//! Dormant operator hook verbs, as `gobby hooks list` and `gobby hooks test` print them
//! (`src/gobby/cli/extensions.py`).

use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::option_suggestion::no_such_option;

mod project;
mod run;

#[cfg(test)]
#[path = "../../tests/hooks_verb.rs"]
mod tests;

const HELP: &str = "Usage: gobby hooks [OPTIONS] COMMAND [ARGS]...

  Manage hook system configuration and testing.

Options:
  --help  Show this message and exit.

Commands:
  disable  Disable hooks for the current project.
  enable   Re-enable hooks for the current project.
  list     List supported hook event types.
  run      Run verification commands for a git hook stage.
  status   Show current hooks configuration from project.json.
  test     Test a hook by sending a test event to the daemon.
";
const LIST_HELP: &str = "Usage: gobby hooks list [OPTIONS]

  List supported hook event types.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
";
const TEST_HELP: &str = "Usage: gobby hooks test [OPTIONS] HOOK_TYPE

  Test a hook by sending a test event to the daemon.

  HOOK_TYPE is the event type to test (e.g., session-start, before-tool).

Options:
  -s, --source [claude|grok|agy|codex|droid]
                                  Source CLI to simulate
  --json                          Output as JSON
  --help                          Show this message and exit.
";

/// Python's `HookEventType` values in enum order, with `_get_hook_description`'s text.
const EVENTS: [(&str, &str); 37] = [
    ("session_start", "Fired when a new session starts"),
    ("session_end", "Fired when a session ends"),
    ("setup", ""),
    ("before_agent", "Fired before agent turn starts"),
    ("after_agent", "Fired after agent turn completes"),
    ("stop", "Fired when agent attempts to stop (can block)"),
    ("interrupt", ""),
    ("user_prompt_expansion", ""),
    ("before_tool", "Fired before a tool is executed (can block)"),
    ("after_tool", "Fired after a tool completes"),
    ("before_tool_selection", "Fired before tool selection"),
    ("post_tool_batch", ""),
    ("before_model", "Fired before model call"),
    ("after_model", "Fired after model call"),
    ("pre_model_switch", ""),
    ("post_model_switch", ""),
    ("pre_compact", "Fired before session context is compacted"),
    ("post_compact", ""),
    ("subagent_start", ""),
    ("subagent_stop", ""),
    ("permission_request", ""),
    ("permission_denied", ""),
    ("notification", "Notification event from CLI"),
    ("message_display", ""),
    ("directory_added", ""),
    ("stop_failure", ""),
    ("task_created", ""),
    ("task_completed", ""),
    ("teammate_idle", ""),
    ("instructions_loaded", ""),
    ("config_change", ""),
    ("cwd_changed", ""),
    ("file_changed", ""),
    ("worktree_create", ""),
    ("worktree_remove", ""),
    ("elicitation", ""),
    ("elicitation_result", ""),
];

const SOURCES: [&str; 5] = ["claude", "grok", "agy", "codex", "droid"];
/// Python's `call_mcp_api` timeout.
const TEST_DEADLINE: Duration = Duration::from_secs(30);
const NOT_RUNNING: &str = "Error: Gobby daemon is not running. Start it with: gobby start\n";
const TEST_FAILED: &str = "Failed to execute test hook\n";

pub(super) async fn run_operator(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    let mut words = arguments.iter().map(String::as_str);
    let command = match words.next() {
        Some("--") => words.next(),
        command => command,
    };
    match command {
        Some("list") => list(&words.collect::<Vec<_>>()),
        Some("run") => {
            let rest: Vec<_> = words.collect();
            run::run(&rest, &context.cwd, &run::Host::current()).await
        }
        _ => match context.client() {
            Ok(client) => run(arguments, &context.cwd, &client).await,
            Err(error) => OperatorOutput::from_error(error),
        },
    }
}

/// Runs `gobby hooks <arguments>`.
pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let mut words = arguments.iter().map(String::as_str);
    let command = match words.next() {
        None => {
            return OperatorOutput {
                exit: 2,
                stderr: HELP.into(),
                ..OperatorOutput::default()
            }
        }
        Some("--help") => return printed(HELP.into()),
        Some("--") => match words.next() {
            Some(word) => word,
            None => return misused(HELP, "Missing command."),
        },
        Some(word) if is_option(word) => {
            let error = match option_name(word) {
                "--help" => ParseError::Bare("Option '--help' does not take a value.".into()),
                option => ParseError::Usage(no_such_option(option, &["--help"])),
            };
            return parse_failure(HELP, error);
        }
        Some(word) => word,
    };
    let rest: Vec<&str> = words.collect();
    match command {
        "list" => list(&rest),
        "test" => test(&rest, client).await,
        "status" => {
            let env = |name: &str| std::env::var_os(name);
            project::status(&rest, cwd, client, &env).await
        }
        "run" => run::run(&rest, cwd, &run::Host::current()).await,
        "enable" => project::enable(&rest, cwd),
        "disable" => project::disable(&rest, cwd),
        other => misused(HELP, &format!("No such command '{other}'.")),
    }
}

fn list(arguments: &[&str]) -> OperatorOutput {
    let parsed = match parse(arguments, false, true) {
        Ok(parsed) => parsed,
        Err(error) => return parse_failure(LIST_HELP, error),
    };
    if parsed.help {
        return printed(LIST_HELP.into());
    }
    if !parsed.positions.is_empty() {
        return misused(LIST_HELP, &extra_arguments(&parsed.positions));
    }
    if parsed.json {
        let events: Value = EVENTS
            .iter()
            .map(|(name, description)| json!({"name": name, "description": description}))
            .collect();
        return printed(python_json(&events));
    }
    let mut stdout = String::from("Supported Hook Event Types:\n\n");
    for (name, description) in EVENTS {
        let _ = writeln!(stdout, "  {name}");
        if !description.is_empty() {
            let _ = writeln!(stdout, "    {description}");
        }
    }
    printed(stdout)
}

async fn test(arguments: &[&str], client: &OperatorClient) -> OperatorOutput {
    let parsed = match parse(arguments, true, true) {
        Ok(parsed) => parsed,
        Err(error) => return parse_failure(TEST_HELP, error),
    };
    if parsed.help {
        return printed(TEST_HELP.into());
    }
    let source = parsed.source.unwrap_or("claude");
    if !SOURCES.contains(&source) {
        let choices = SOURCES.map(|choice| format!("'{choice}'")).join(", ");
        return misused(
            TEST_HELP,
            &format!("Invalid value for '--source' / '-s': '{source}' is not one of {choices}."),
        );
    }
    let Some((hook_type, extra)) = parsed.positions.split_first() else {
        return misused(TEST_HELP, "Missing argument 'HOOK_TYPE'.");
    };
    if !extra.is_empty() {
        return misused(TEST_HELP, &extra_arguments(extra));
    }
    // Python's payload, unchanged: no machine identity is sent, so the native door refuses it
    // until #26029 supplies an execute path for test events.
    let payload = json!({
        "schema_version": 1,
        "response_capability": "hook-response.v1",
        "enqueued_at": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "critical": false,
        "hook_type": hook_type,
        "source": source,
        "input_data": {
            "session_id": "test-session-cli",
            "tool_name": hook_type.to_lowercase().contains("tool").then_some("test_tool"),
        },
    });
    let reply = match client
        .request_with_deadline(
            Method::POST,
            &["api", "hooks", "execute"],
            &[],
            None,
            Some(&payload),
            TEST_DEADLINE,
        )
        .await
    {
        Ok(reply) => reply,
        // No connection: Python's health check prints this before any request.
        Err(error) if error.message == "daemon request failed" => {
            return failed(NOT_RUNNING.into())
        }
        Err(error) => {
            return failed(format!(
                "Error: {}\n{TEST_FAILED}",
                escape_terminal_text(&error.message)
            ))
        }
    };
    if reply.status != StatusCode::OK {
        // Every 5xx shows its status alone (standing security rule): no server body prints.
        let message = if reply.text.is_empty() || reply.status.is_server_error() {
            format!("HTTP {}", reply.status.as_u16())
        } else {
            escape_terminal_text(&reply.text).into_owned()
        };
        return failed(format!("Error: {message}\n{TEST_FAILED}"));
    }
    let result = match reply.body {
        None => {
            return failed(format!(
                "Error: daemon returned non-JSON HTTP 200\n{TEST_FAILED}"
            ))
        }
        Some(Value::Null) => return failed(TEST_FAILED.into()),
        Some(result) => result,
    };
    if parsed.json {
        return printed(python_json(&result));
    }
    if !result.is_object() {
        // Python's text form calls `.get` on the reply and fails with exit 1.
        return failed(format!(
            "Error: daemon returned a non-object reply\n{TEST_FAILED}"
        ));
    }
    let field = |name: &str| result.get(name).unwrap_or(&Value::Null);
    let mut stdout = format!(
        "Hook test: {}\n  Source: {source}\n  Decision: {}\n",
        escape_terminal_text(hook_type),
        escape_terminal_text(&decision(field("decision"), field("continue"))),
    );
    let reason = field("reason");
    if truthy(reason) {
        let _ = writeln!(
            stdout,
            "  Reason: {}",
            escape_terminal_text(&python_str(reason))
        );
    }
    let context = field("inject_context");
    if truthy(context) {
        let head: String = python_str(context).chars().take(100).collect();
        let _ = writeln!(stdout, "  Context: {}...", escape_terminal_text(&head));
    }
    printed(stdout)
}

/// Python's `_format_hook_test_decision`.
fn decision(decision: &Value, continue_value: &Value) -> String {
    if let Value::String(decision) = decision {
        return match decision.as_str() {
            "allow" | "accept" => "success".into(),
            "deny" | "block" | "cancel" => "deny".into(),
            other => other.into(),
        };
    }
    match continue_value {
        Value::Bool(true) => "success".into(),
        Value::Bool(false) => "deny".into(),
        Value::Null => "unknown".into(),
        other => python_str(other),
    }
}

/// Python's truth value of a decoded JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}

/// Python's `str()` of a decoded scalar. An array or object prints as compact JSON, where
/// Python prints its repr (a recorded difference).
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Null => "None".into(),
        other => other.to_string(),
    }
}

/// `json.dumps(value, indent=2)` with Python's default `ensure_ascii`, plus Click's newline.
/// Only string contents can hold a character above `~`, so escaping after serialization
/// leaves the structure alone.
fn python_json(value: &Value) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
    let mut output = String::with_capacity(pretty.len() + 1);
    for character in pretty.chars() {
        if character > '~' {
            let mut units = [0_u16; 2];
            for unit in character.encode_utf16(&mut units) {
                let _ = write!(output, "\\u{unit:04x}");
            }
        } else {
            output.push(character);
        }
    }
    output.push('\n');
    output
}

/// A subcommand's arguments as Click's parser splits them.
#[derive(Default)]
struct Parsed<'a> {
    positions: Vec<&'a str>,
    source: Option<&'a str>,
    json: bool,
    help: bool,
}

/// A parse failure: a message Click prints under the usage line, or one it prints bare.
enum ParseError {
    Usage(String),
    Bare(String),
}

fn parse<'a>(
    arguments: &[&'a str],
    takes_source: bool,
    takes_json: bool,
) -> Result<Parsed<'a>, ParseError> {
    let mut parsed = Parsed::default();
    let mut words = arguments.iter().copied();
    let mut positional_only = false;
    while let Some(word) = words.next() {
        if positional_only || !is_option(word) {
            parsed.positions.push(word);
        } else if word == "--" {
            positional_only = true;
        } else if let Some(long) = word.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            let option = format!("--{name}");
            match name {
                "source" if takes_source => {
                    let value = value
                        .or_else(|| words.next())
                        .ok_or_else(|| requires_argument(&option))?;
                    parsed.source = Some(value);
                }
                "json" | "help" if value.is_some() && (takes_json || name == "help") => {
                    return Err(ParseError::Bare(format!(
                        "Option '{option}' does not take a value."
                    )))
                }
                "json" if takes_json => parsed.json = true,
                "help" => parsed.help = true,
                _ => {
                    let known = [
                        Some("--help"),
                        takes_json.then_some("--json"),
                        takes_source.then_some("--source"),
                    ];
                    let long_options: Vec<&str> = known.into_iter().flatten().collect();
                    return Err(ParseError::Usage(no_such_option(&option, &long_options)));
                }
            }
        } else {
            // A short-option cluster: `-s` takes the rest of the word, or else the next word.
            let cluster = &word[1..];
            let Some(letter) = cluster.chars().next() else {
                continue;
            };
            if letter != 's' || !takes_source {
                return Err(ParseError::Usage(no_such_option(
                    &format!("-{letter}"),
                    &[],
                )));
            }
            let attached = &cluster[1..];
            let value = if attached.is_empty() {
                words.next().ok_or_else(|| requires_argument("-s"))?
            } else {
                attached
            };
            parsed.source = Some(value);
        }
    }
    Ok(parsed)
}

fn is_option(word: &str) -> bool {
    word.starts_with('-') && word != "-"
}

/// The option Click names for a word: a long option without `=value`, or the first short one.
fn option_name(word: &str) -> &str {
    if word.starts_with("--") {
        return word.split_once('=').map_or(word, |(name, _)| name);
    }
    word.char_indices()
        .nth(2)
        .map_or(word, |(end, _)| &word[..end])
}

fn requires_argument(option: &str) -> ParseError {
    ParseError::Bare(format!("Option '{option}' requires an argument."))
}

fn extra_arguments(extra: &[&str]) -> String {
    let noun = if extra.len() == 1 {
        "argument"
    } else {
        "arguments"
    };
    format!("Got unexpected extra {noun} ({})", extra.join(" "))
}

fn parse_failure(help: &str, error: ParseError) -> OperatorOutput {
    match error {
        ParseError::Usage(message) => misused(help, &message),
        ParseError::Bare(message) => OperatorOutput {
            exit: 2,
            stderr: format!("Error: {}\n", escape_terminal_text(&message)),
            ..OperatorOutput::default()
        },
    }
}

/// A usage error as Click prints it, under the usage line that starts `help`.
fn misused(help: &str, message: &str) -> OperatorOutput {
    let usage = help.lines().next().unwrap_or_default();
    let command = usage
        .trim_start_matches("Usage: ")
        .split(" [OPTIONS]")
        .next()
        .unwrap_or_default();
    OperatorOutput {
        exit: 2,
        stderr: format!(
            "{usage}\nTry '{command} --help' for help.\n\nError: {}\n",
            escape_terminal_text(message)
        ),
        ..OperatorOutput::default()
    }
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn failed(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr,
        ..OperatorOutput::default()
    }
}
