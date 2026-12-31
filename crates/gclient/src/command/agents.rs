//! Dormant operator entry point for agent definitions and runs.

use std::{borrow::Cow, collections::HashMap, path::Path};

use reqwest::{Method, StatusCode};
use serde_json::Value;

use super::{
    operator::{escape_terminal_multiline, escape_terminal_text, OperatorClient, OperatorOutput},
    operator_dispatch::OperatorContext,
    option_suggestion::no_such_option,
    rollback::python_repr,
    sessions, CommandError,
};

mod definitions;
mod lifecycle;
mod reads;

const GROUP_HELP: &str = "Usage: gobby agents [OPTIONS] COMMAND [ARGS]...\n\n  Manage agent definitions and runs.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  check    Validate an agent definition without executing it.\n  cleanup  Clean up stale agent runs.\n  kill     Kill a running agent process.\n  list     List agent definitions.\n  runs     Manage agent run instances.\n  show     Show details for an agent definition.\n  spawn    Spawn a new agent with the given prompt.\n  stats    Show agent run statistics.\n  status   Check status of an agent run (UUID or prefix).\n  steps    Show the agent-step instance for a session.\n  stop     Stop a running agent and cancel the run.\n";
const RUNS_HELP: &str = "Usage: gobby agents runs [OPTIONS] COMMAND [ARGS]...\n\n  Manage agent run instances.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  list  List agent runs.\n  show  Show details for an agent run (UUID or prefix).\n";
const STATUSES: &[&str] = &[
    "pending",
    "running",
    "success",
    "error",
    "timeout",
    "cancelled",
];

#[derive(Clone, Copy)]
enum Verb {
    List,
    Show,
    RunsList,
    RunsShow,
    Status,
    Stats,
    Steps,
    Check,
    Spawn,
    Stop,
    Kill,
    Cleanup,
}

struct Spec {
    command: &'static str,
    positional: Option<&'static str>,
    description: &'static str,
    values: &'static [&'static str],
    flags: &'static [&'static str],
}

impl Verb {
    fn spec(self) -> Spec {
        let (command, positional, description, values, flags): (_, _, _, &[_], &[_]) = match self {
            Self::List => (
                "list",
                None,
                "List agent definitions.",
                &["--surface"],
                &["--enabled", "--disabled", "--json"],
            ),
            Self::Show => (
                "show",
                Some("NAME"),
                "Show details for an agent definition.",
                &[],
                &["--json"],
            ),
            Self::RunsList => (
                "runs list",
                None,
                "List agent runs.",
                &["--session", "--status", "--limit"],
                &["--json"],
            ),
            Self::RunsShow => (
                "runs show",
                Some("RUN_REF"),
                "Show details for an agent run (UUID or prefix).",
                &[],
                &["--json"],
            ),
            Self::Status => (
                "status",
                Some("RUN_REF"),
                "Check status of an agent run (UUID or prefix).",
                &[],
                &[],
            ),
            Self::Stats => (
                "stats",
                None,
                "Show agent run statistics.",
                &["--session"],
                &[],
            ),
            Self::Steps => (
                "steps",
                None,
                "Show the agent-step instance for a session.",
                &["--session"],
                &["--json"],
            ),
            Self::Check => (
                "check",
                Some("NAME"),
                "Validate an agent definition without executing it.",
                &[],
                &["--json"],
            ),
            Self::Spawn => (
                "spawn",
                Some("PROMPT"),
                "Spawn a new agent with the given prompt.",
                &[
                    "--session",
                    "--workflow",
                    "--task",
                    "--provider",
                    "--model",
                    "--network",
                    "--reasoning-effort",
                    "--timeout",
                ],
                &[
                    "--claim",
                    "--no-claim",
                    "--reasoning-required",
                    "--no-reasoning-required",
                    "--json",
                ],
            ),
            Self::Stop => (
                "stop",
                Some("RUN_REF"),
                "Stop a running agent and cancel the run.",
                &[],
                &["--yes"],
            ),
            Self::Kill => (
                "kill",
                Some("RUN_REF"),
                "Kill a running agent process.",
                &[],
                &["--force", "--stop", "--yes"],
            ),
            Self::Cleanup => (
                "cleanup",
                None,
                "Clean up stale agent runs.",
                &["--timeout"],
                &["--dry-run"],
            ),
        };
        Spec {
            command,
            positional,
            description,
            values,
            flags,
        }
    }

    fn long_option(self, short: char) -> Option<&'static str> {
        match (self, short) {
            (Self::RunsList | Self::Steps | Self::Stats | Self::Spawn, 's') => Some("--session"),
            (Self::RunsList, 'n') => Some("--limit"),
            (Self::Spawn, 'w') => Some("--workflow"),
            (Self::Spawn, 't') => Some("--task"),
            (Self::Spawn, 'p') => Some("--provider"),
            (Self::Kill, 'f') => Some("--force"),
            (Self::Kill, 's') => Some("--stop"),
            (Self::Kill, 'y') => Some("--yes"),
            (Self::Cleanup, 't') => Some("--timeout"),
            (Self::Cleanup, 'd') => Some("--dry-run"),
            _ => None,
        }
    }
}

struct Args<'a> {
    word: &'a str,
    options: HashMap<&'static str, &'a str>,
}

impl<'a> Args<'a> {
    fn get(&self, key: &str) -> Option<&'a str> {
        self.options.get(key).copied()
    }

    fn has(&self, key: &str) -> bool {
        self.options.contains_key(key)
    }
}

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, rest) = match select(arguments) {
        Ok(selected) => selected,
        Err(output) => return output,
    };
    let args = match parse(verb, rest) {
        Ok(args) => args,
        Err(output) => return output,
    };
    let result = match verb {
        Verb::List | Verb::Show => definitions::run(verb, args, context).await,
        Verb::Spawn | Verb::Stop | Verb::Kill | Verb::Cleanup => {
            lifecycle::run(verb, args, context).await
        }
        _ => reads::run(verb, args, context).await,
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

fn select(arguments: &[String]) -> Result<(Verb, &[String]), OperatorOutput> {
    let (verb, rest) = group(arguments, "agents", GROUP_HELP)?;
    let selected = match verb {
        "list" => Verb::List,
        "show" => Verb::Show,
        "status" => Verb::Status,
        "stats" => Verb::Stats,
        "steps" => Verb::Steps,
        "check" => Verb::Check,
        "spawn" => Verb::Spawn,
        "stop" => Verb::Stop,
        "kill" => Verb::Kill,
        "cleanup" => Verb::Cleanup,
        "runs" => {
            let (verb, rest) = group(rest, "agents runs", RUNS_HELP)?;
            return match verb {
                "list" => Ok((Verb::RunsList, rest)),
                "show" => Ok((Verb::RunsShow, rest)),
                _ => Err(unknown_command("agents runs", verb)),
            };
        }
        _ => return Err(unknown_command("agents", verb)),
    };
    Ok((selected, rest))
}

fn group<'a>(
    arguments: &'a [String],
    command: &str,
    help: &str,
) -> Result<(&'a str, &'a [String]), OperatorOutput> {
    match arguments.split_first() {
        None => Err(output(2, String::new(), help.to_owned())),
        Some((word, _)) if word == "--help" => Err(stdout(help.to_owned())),
        Some((word, _)) if word.starts_with('-') => Err(usage(
            command,
            " COMMAND [ARGS]...",
            &no_such_option(word, &["--help"]),
        )),
        Some((word, rest)) => Ok((word, rest)),
    }
}

fn unknown_command(group: &str, word: &str) -> OperatorOutput {
    usage(
        group,
        " COMMAND [ARGS]...",
        &format!("No such command {}.", python_repr(word)),
    )
}

fn usage(command: &str, suffix: &str, problem: &str) -> OperatorOutput {
    output(2, String::new(), format!("Usage: gobby {command} [OPTIONS]{suffix}\nTry 'gobby {command} --help' for help.\n\nError: {problem}\n"))
}

fn parse(verb: Verb, arguments: &[String]) -> Result<Args<'_>, OperatorOutput> {
    let spec = verb.spec();
    let command = format!("agents {}", spec.command);
    let suffix = spec
        .positional
        .map_or_else(String::new, |name| format!(" {name}"));
    let fail = |problem: &str| usage(&command, &suffix, problem);
    let mut words = Vec::new();
    let mut options = HashMap::new();
    let mut remaining = arguments.iter();
    let mut positional = false;
    let long_options = spec
        .values
        .iter()
        .chain(spec.flags)
        .copied()
        .chain(["--help"])
        .collect::<Vec<_>>();
    while let Some(argument) = remaining.next().map(String::as_str) {
        if positional || !argument.starts_with('-') || argument == "-" {
            words.push(argument);
        } else if argument == "--" {
            positional = true;
        } else if argument == "--help" {
            let mut help = format!(
                "Usage: gobby {command} [OPTIONS]{suffix}\n\n  {}\n\nOptions:\n",
                spec.description
            );
            for flag in spec.values {
                help.push_str(&format!("  {flag} TEXT\n"));
            }
            for flag in spec.flags {
                help.push_str(&format!("  {flag}\n"));
            }
            help.push_str("  --help  Show this message and exit.\n");
            return Err(stdout(help));
        } else if argument.starts_with("--") {
            let (flag, inline) = argument
                .split_once('=')
                .map_or((argument, None), |(flag, value)| (flag, Some(value)));
            if let Some(&flag) = spec.values.iter().find(|&&value| value == flag) {
                let value = inline
                    .or_else(|| remaining.next().map(String::as_str))
                    .ok_or_else(|| fail(&format!("Option '{flag}' requires an argument.")))?;
                set_option(&mut options, flag, value);
            } else if let Some(&flag) = spec.flags.iter().find(|&&value| value == flag) {
                if inline.is_some() {
                    return Err(fail(&format!("Option '{flag}' does not take a value.")));
                }
                set_option(&mut options, flag, "");
            } else {
                return Err(fail(&no_such_option(flag, &long_options)));
            }
        } else {
            let mut short = argument[1..].char_indices();
            while let Some((offset, character)) = short.next() {
                let Some(flag) = verb.long_option(character) else {
                    return Err(fail(&no_such_option(
                        &format!("-{character}"),
                        &long_options,
                    )));
                };
                if spec.values.contains(&flag) {
                    let inline = &argument[1 + offset + character.len_utf8()..];
                    let value = if inline.is_empty() {
                        remaining.next().map(String::as_str)
                    } else {
                        Some(inline)
                    };
                    let value = value.ok_or_else(|| {
                        fail(&format!("Option '-{character}' requires an argument."))
                    })?;
                    set_option(&mut options, flag, value);
                    break;
                }
                set_option(&mut options, flag, "");
            }
        }
    }
    let word = match (spec.positional, words.as_slice()) {
        (Some(_), [word]) => *word,
        (Some(name), []) => return Err(fail(&format!("Missing argument '{name}'."))),
        (None, []) => "",
        (positional, words) => {
            let extra = words[usize::from(positional.is_some())..].join(" ");
            return Err(fail(&format!("Got unexpected extra argument ({extra})")));
        }
    };
    let args = Args { word, options };
    if matches!(verb, Verb::Spawn) {
        if !args.has("--session") {
            return Err(fail("Missing option '--session' / '-s'."));
        }
        if args.has("--reasoning-required") && !args.has("--reasoning-effort") {
            return Err(fail("--reasoning-required requires --reasoning-effort. Provide --reasoning-effort with a supported value."));
        }
        if let Some(value) = args
            .get("--network")
            .filter(|value| !["none", "trusted"].contains(value))
        {
            return Err(fail(&format!(
                "Invalid value for '--network': {} is not one of 'none', 'trusted'.",
                python_repr(value)
            )));
        }
    }
    if let Some(status) = args
        .get("--status")
        .filter(|status| !STATUSES.contains(status))
    {
        return Err(fail(&format!("Invalid value for '--status': {} is not one of 'pending', 'running', 'success', 'error', 'timeout', 'cancelled'.", python_repr(status))));
    }
    for (flag, alias) in [
        ("--limit", "'-n' / '--limit'"),
        ("--timeout", "'-t' / '--timeout'"),
    ] {
        if let Some(value) = args.get(flag) {
            let float = matches!(verb, Verb::Spawn);
            let valid = if float {
                value.parse::<f64>().is_ok_and(f64::is_finite)
            } else {
                value.parse::<i64>().is_ok()
            };
            if !valid {
                let (name, kind) = if float {
                    ("'--timeout'", "float")
                } else {
                    (alias, "integer")
                };
                return Err(fail(&format!(
                    "Invalid value for {name}: {} is not a valid {kind}.",
                    python_repr(value)
                )));
            }
        }
    }
    Ok(args)
}

fn set_option<'a>(
    options: &mut HashMap<&'static str, &'a str>,
    flag: &'static str,
    value: &'a str,
) {
    let complement = match flag {
        "--enabled" => "--disabled",
        "--disabled" => "--enabled",
        "--claim" => "--no-claim",
        "--no-claim" => "--claim",
        "--reasoning-required" => "--no-reasoning-required",
        "--no-reasoning-required" => "--reasoning-required",
        _ => "",
    };
    options.remove(complement);
    options.insert(flag, value);
}

async fn session(
    reference: &str,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<String, CommandError> {
    let body = sessions::lookup(reference, cwd, client)
        .await?
        .into_json()?;
    if body["success"] == true && body["result"]["found"] == true {
        if let Some(id) = body["result"]["id"].as_str() {
            return Ok(id.to_owned());
        }
    }
    Err(error(format!(
        "Error: Session {} not found",
        python_repr(reference)
    )))
}

async fn run_detail(client: &OperatorClient, reference: &str) -> Result<Value, CommandError> {
    const PATH: &[&str] = &["api", "agents", "operator", "run-detail"];
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(error("Error: Agent run reference cannot be empty"));
    }
    let reply = client
        .request(Method::GET, PATH, &[("run_ref", reference)], None, None)
        .await?;
    let reference = escape_terminal_text(reference);
    if reply.status == StatusCode::NOT_FOUND {
        return Err(error(format!("Error: Agent run not found: {reference}")));
    }
    if reply.status == StatusCode::CONFLICT {
        let mut message = format!("Ambiguous agent run reference '{reference}' matches:\n");
        if let Some(matches) = reply
            .body
            .as_ref()
            .and_then(|body| body["matches"].as_array())
        {
            for id in matches.iter().filter_map(Value::as_str) {
                message.push_str(&format!("  {}\n", escape_terminal_text(id)));
            }
        }
        message.push_str(&format!(
            "Error: Ambiguous agent run reference: {reference}"
        ));
        return Err(error(message));
    }
    let mut body = reply.into_json()?;
    if !body["run"].is_object() {
        return Err(CommandError::connection("invalid run detail response"));
    }
    Ok(body["run"].take())
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("")
}

fn display(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(value) => value.clone(),
        value => value.to_string(),
    }
}

fn prefix(value: &str, count: usize) -> &str {
    value
        .char_indices()
        .nth(count)
        .map_or(value, |(end, _)| &value[..end])
}

fn output(exit: i32, stdout: String, stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit,
        stdout: safe_render(stdout),
        stderr: safe_render(stderr),
    }
}
fn stdout(stdout: String) -> OperatorOutput {
    output(0, stdout, String::new())
}
fn error(message: impl Into<String>) -> CommandError {
    CommandError {
        code: 1,
        message: safe_render(message.into()),
    }
}

fn safe_render(text: String) -> String {
    match escape_terminal_multiline(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(safe) => safe,
    }
}
