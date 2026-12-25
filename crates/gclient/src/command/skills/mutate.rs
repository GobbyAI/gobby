//! `gobby skills enable|disable NAME` and `gobby skills meta get|set|unset`: Python's local
//! writes as one lookup of the global row and one `PUT /api/skills/{id}` of the field.

use gobby_core::json::{indent::dumps2, python_float_repr, Json};
use reqwest::{Method, StatusCode};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::meta_value::{parse_value, TOO_DEEP};
use super::{global_row, is_option, split_option, stdout, unknown_option, usage_error};
use crate::command::operator::{
    escape_terminal_multiline, escape_terminal_text, OperatorClient, OperatorOutput,
};
use crate::command::CommandError;

const META_COMMAND: &str = "gobby skills meta";
const META_USAGE: &str = "Usage: gobby skills meta [OPTIONS] COMMAND [ARGS]...";
const META_HELP: &str = concat!(
    "Usage: gobby skills meta [OPTIONS] COMMAND [ARGS]...\n",
    "\n  Manage skill metadata fields.\n\nOptions:\n",
    "  --help  Show this message and exit.\n\nCommands:\n",
    "  get    Get a metadata field value.\n",
    "  set    Set a metadata field value.\n",
    "  unset  Remove a metadata field.\n",
);
const ENABLE_HELP: &str = concat!(
    "Usage: gobby skills enable [OPTIONS] NAME\n\n  Enable a skill.\n\n",
    "  NAME is the skill name to enable.\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);
const DISABLE_HELP: &str = concat!(
    "Usage: gobby skills disable [OPTIONS] NAME\n\n  Disable a skill.\n\n",
    "  NAME is the skill name to disable.\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);
const GET_HELP: &str = concat!(
    "Usage: gobby skills meta get [OPTIONS] NAME KEY\n\n",
    "  Get a metadata field value.\n\n",
    "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
    "  nested keys).\n\n",
    "  Examples:     gobby skills meta get my-skill author     gobby skills meta get\n",
    "  my-skill skillport.category\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);
const SET_HELP: &str = concat!(
    "Usage: gobby skills meta set [OPTIONS] NAME KEY VALUE\n\n",
    "  Set a metadata field value.\n\n",
    "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
    "  nested keys). VALUE is the value to set.\n\n",
    "  Examples:     gobby skills meta set my-skill author \"John Doe\"     gobby\n",
    "  skills meta set my-skill skillport.category git\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);
const UNSET_HELP: &str = concat!(
    "Usage: gobby skills meta unset [OPTIONS] NAME KEY\n\n",
    "  Remove a metadata field.\n\n",
    "  NAME is the skill name. KEY is the metadata field (supports dot notation for\n",
    "  nested keys).\n\n",
    "  Examples:     gobby skills meta unset my-skill author     gobby skills meta\n",
    "  unset my-skill skillport.tags\n\nOptions:\n",
    "  --help  Show this message and exit.\n",
);

/// The stderr head Python puts before a failed metadata write's exception text.
const METADATA_ERROR: &str = "Error updating skill metadata: ";

/// One subcommand's click names: its command line, usage line and help.
struct Command {
    command: &'static str,
    usage: &'static str,
    help: &'static str,
}

const ENABLE: Command = Command {
    command: "gobby skills enable",
    usage: "Usage: gobby skills enable [OPTIONS] NAME",
    help: ENABLE_HELP,
};
const DISABLE: Command = Command {
    command: "gobby skills disable",
    usage: "Usage: gobby skills disable [OPTIONS] NAME",
    help: DISABLE_HELP,
};
const GET: Command = Command {
    command: "gobby skills meta get",
    usage: "Usage: gobby skills meta get [OPTIONS] NAME KEY",
    help: GET_HELP,
};
const SET: Command = Command {
    command: "gobby skills meta set",
    usage: "Usage: gobby skills meta set [OPTIONS] NAME KEY VALUE",
    help: SET_HELP,
};
const UNSET: Command = Command {
    command: "gobby skills meta unset",
    usage: "Usage: gobby skills meta unset [OPTIONS] NAME KEY",
    help: UNSET_HELP,
};

/// `enable NAME` or `disable NAME`: Python writes `enabled` even when it already holds it.
pub(super) async fn toggle<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
    enabled: bool,
) -> Result<OperatorOutput, CommandError> {
    let (spec, head, done) = if enabled {
        (&ENABLE, "Error enabling skill: ", "Enabled")
    } else {
        (&DISABLE, "Error disabling skill: ", "Disabled")
    };
    let Some(arguments) = parse(args, spec, &["NAME"])? else {
        return Ok(stdout(spec.help.into()));
    };
    let name = arguments[0];
    let Some(row) = global_row(client, name).await? else {
        return Ok(not_found(name));
    };
    put(client, &row, &json!({"enabled": enabled}), head).await?;
    Ok(stdout(format!(
        "{done} skill: {}\n",
        escape_terminal_text(name)
    )))
}

/// The `meta` group: `get`, `set` and `unset`.
pub(super) async fn meta<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let mut args = args.peekable();
    if args.peek().is_none() {
        return Ok(OperatorOutput {
            exit: 2,
            stderr: META_HELP.into(),
            ..OperatorOutput::default()
        });
    }
    let mut help = false;
    while args.peek().is_some_and(|arg| is_option(arg)) {
        match args.next() {
            Some("--help") => help = true,
            Some("--") | None => break,
            Some(arg) => return Err(unknown_option(arg, &["--help"], META_USAGE, META_COMMAND)),
        }
    }
    if help {
        return Ok(stdout(META_HELP.into()));
    }
    match args.next() {
        Some("get") => get(args, client).await,
        Some("set") => set(args, client).await,
        Some("unset") => unset(args, client).await,
        Some(command) => Err(usage_error(
            META_USAGE,
            META_COMMAND,
            &format!("No such command '{command}'."),
        )),
        None => Err(usage_error(META_USAGE, META_COMMAND, "Missing command.")),
    }
}

async fn get<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let Some(arguments) = parse(args, &GET, &["NAME", "KEY"])? else {
        return Ok(stdout(GET_HELP.into()));
    };
    let (name, key) = (arguments[0], arguments[1]);
    let Some(row) = global_row(client, name).await? else {
        return Ok(not_found(name));
    };
    let metadata = &row["metadata"];
    if python_falsy(metadata) {
        return Ok(stdout("null\n".into()));
    }
    // Python's `get_nested_value`: a stored null reads as a missing key.
    match nested(metadata, key).filter(|value| !value.is_null()) {
        Some(value) => Ok(stdout(format!("{}\n", python_str(value)))),
        None => Ok(OperatorOutput {
            exit: 1,
            stdout: key_not_found(key),
            ..OperatorOutput::default()
        }),
    }
}

async fn set<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let Some(arguments) = parse(args, &SET, &["NAME", "KEY", "VALUE"])? else {
        return Ok(stdout(SET_HELP.into()));
    };
    let (name, key, text) = (arguments[0], arguments[1], arguments[2]);
    let Some(row) = global_row(client, name).await? else {
        return Ok(not_found(name));
    };
    let value = parse_value(text).map_err(metadata_error)?;
    let mut metadata = mapping(&row["metadata"])?;
    set_nested(&mut metadata, key, value);
    let body = json!({"metadata": metadata});
    // A dotted KEY nests the VALUE further. `Json::parse` refuses text past `MAX_DEPTH`, and
    // the text checked is the compact serialization the PUT sends.
    if Json::parse(&body.to_string()).is_err() {
        return Err(metadata_error(TOO_DEEP));
    }
    put(client, &row, &body, METADATA_ERROR).await?;
    Ok(stdout(format!(
        "Set {} = {}\n",
        escape_terminal_text(key),
        escape_terminal_multiline(text)
    )))
}

async fn unset<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let Some(arguments) = parse(args, &UNSET, &["NAME", "KEY"])? else {
        return Ok(stdout(UNSET_HELP.into()));
    };
    let (name, key) = (arguments[0], arguments[1]);
    let Some(row) = global_row(client, name).await? else {
        return Ok(not_found(name));
    };
    if python_falsy(&row["metadata"]) {
        return Ok(stdout(key_not_found(key)));
    }
    let mut metadata = mapping(&row["metadata"])?;
    unset_nested(&mut metadata, key);
    put(client, &row, &json!({"metadata": metadata}), METADATA_ERROR).await?;
    Ok(stdout(format!("Unset {}\n", escape_terminal_text(key))))
}

/// Click's parse of a command with only `--help` and the positional `names`: `None` asks
/// for help. An unknown option is an error even after `--help`, as click parses first.
fn parse<'a>(
    mut args: impl Iterator<Item = &'a str>,
    spec: &Command,
    names: &[&str],
) -> Result<Option<Vec<&'a str>>, CommandError> {
    let mut help = false;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            positional.extend(args.by_ref());
            break;
        }
        if !is_option(arg) {
            positional.push(arg);
            continue;
        }
        match split_option(arg) {
            ("--help", None) => help = true,
            _ => return Err(unknown_option(arg, &["--help"], spec.usage, spec.command)),
        }
    }
    if help {
        return Ok(None);
    }
    if let Some(missing) = names.get(positional.len()) {
        return Err(usage_error(
            spec.usage,
            spec.command,
            &format!("Missing argument '{missing}'."),
        ));
    }
    let extra = &positional[names.len()..];
    if !extra.is_empty() {
        let noun = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(usage_error(
            spec.usage,
            spec.command,
            &format!("Got unexpected extra {noun} ({})", extra.join(" ")),
        ));
    }
    Ok(Some(positional))
}

/// One `PUT` of the looked-up row. A 404 or 422 whose `detail` is a string prints it after
/// `head`, as Python prints its local exception; every other refusal keeps the client's text.
async fn put(
    client: &OperatorClient,
    row: &Value,
    body: &Value,
    head: &str,
) -> Result<(), CommandError> {
    let id = row["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| CommandError::connection("invalid skills list response"))?
        .to_string();
    let reply = client
        .request(Method::PUT, &["api", "skills", &id], &[], None, Some(body))
        .await?;
    if matches!(
        reply.status,
        StatusCode::NOT_FOUND | StatusCode::UNPROCESSABLE_ENTITY
    ) {
        if let Some(detail) = reply
            .body
            .as_ref()
            .and_then(|body| body.get("detail"))
            .and_then(Value::as_str)
        {
            return Err(CommandError {
                code: 1,
                message: format!("{head}{}", escape_terminal_text(detail)),
            });
        }
    }
    reply.into_json().map(drop)
}

fn not_found(name: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Skill not found: {}\n", escape_terminal_text(name)),
        ..OperatorOutput::default()
    }
}

fn key_not_found(key: &str) -> String {
    format!("Key not found: {}\n", escape_terminal_text(key))
}

fn metadata_error(reason: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("{METADATA_ERROR}{reason}"),
    }
}

/// Python's `not metadata`.
fn python_falsy(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Bool(flag) => !flag,
        Value::Number(number) => number.as_f64() == Some(0.0),
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(entries) => entries.is_empty(),
    }
}

/// The metadata mapping to change, empty when Python's `metadata or {}` would start empty.
/// Python fails on any other stored shape before writing.
fn mapping(metadata: &Value) -> Result<Map<String, Value>, CommandError> {
    match metadata {
        Value::Object(entries) => Ok(entries.clone()),
        other if python_falsy(other) => Ok(Map::new()),
        _ => Err(metadata_error("metadata is not a mapping")),
    }
}

/// Python's `get_nested_value`: follow dotted `key` through mappings only.
fn nested<'v>(metadata: &'v Value, key: &str) -> Option<&'v Value> {
    key.split('.')
        .try_fold(metadata, |current, part| current.as_object()?.get(part))
}

/// Python's `set_nested_value`: a missing or non-mapping parent becomes an empty mapping in
/// its place, and the last part is set in place or appended.
fn set_nested(metadata: &mut Map<String, Value>, key: &str, value: Value) {
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut current = metadata;
    for part in parts {
        let slot = current
            .entry(part)
            .or_insert_with(|| Value::Object(Map::new()));
        if !slot.is_object() {
            *slot = Value::Object(Map::new());
        }
        let Value::Object(next) = slot else {
            return;
        };
        current = next;
    }
    current.insert(last.to_owned(), value);
}

/// Python's `unset_nested_value`: a path through anything but mappings changes nothing,
/// and an emptied parent stays.
fn unset_nested(metadata: &mut Map<String, Value>, key: &str) {
    let mut parts: Vec<&str> = key.split('.').collect();
    let last = parts.pop().unwrap_or_default();
    let mut current = metadata;
    for part in parts {
        let Some(Value::Object(next)) = current.get_mut(part) else {
            return;
        };
        current = next;
    }
    current.shift_remove(last);
}

/// Python's `str()` of a metadata value: text as itself (terminal controls escaped, line
/// breaks kept), `True`/`False`, numbers by `repr`, containers by `json.dumps(indent=2)`.
fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => escape_terminal_multiline(text).into_owned(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => match Json::from(other) {
            Json::Int(digits) => digits,
            Json::Float(number) => python_float_repr(number),
            json => dumps2(&json),
        },
    }
}
