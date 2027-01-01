//! Dormant operator commands for skills.

use std::{borrow::Borrow, fmt::Write, path::Path};

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::option_suggestion::no_such_option;
use super::CommandError;

const GROUP_USAGE: &str = "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...";
const LIST_USAGE: &str = "Usage: gobby skills list [OPTIONS]";
/// The long options Click knows for `skills list`, for its suggestion.
const LIST_LONG_OPTIONS: &[&str] = &[
    "--category",
    "--disabled",
    "--enabled",
    "--help",
    "--json",
    "--limit",
    "--tags",
];

const GROUP_HELP: &str = concat!(
    "Usage: gobby skills [OPTIONS] COMMAND [ARGS]...\n",
    "\n  Manage Gobby skills.\n\nOptions:\n  --help  Show this message and exit.\n",
    "\nCommands:\n",
    "  disable   Disable a skill.\n",
    "  doc       Generate documentation for installed skills.\n",
    "  enable    Enable a skill.\n",
    "  hub       Manage skill hubs (registries).\n",
    "  init      Initialize skills directory for the current project.\n",
    "  install   Install a skill from a source.\n",
    "  list      List installed skills.\n",
    "  meta      Manage skill metadata fields.\n",
    "  new       Create a new skill scaffold.\n",
    "  remove    Remove an installed skill.\n",
    "  search    Search for skills across configured hubs.\n",
    "  show      Show details of a specific skill.\n",
    "  update    Update an installed skill from its source.\n",
    "  validate  Validate a SKILL.md file against the Agent Skills specification.\n",
);

const LIST_HELP: &str = concat!(
    "Usage: gobby skills list [OPTIONS]\n",
    "\n  List installed skills.\n\nOptions:\n",
    "  -c, --category TEXT     Filter by category\n",
    "  -t, --tags TEXT         Filter by tags (comma-separated)\n",
    "  --enabled / --disabled  Filter by enabled status\n",
    "  -n, --limit INTEGER     Maximum skills to show\n",
    "  --json                  Output as JSON\n",
    "  --help                  Show this message and exit.\n",
);

/// Run the skills group, resolving a daemon client only for remote commands.
pub(super) async fn run_operator(
    arguments: &[String],
    context: &OperatorContext,
) -> OperatorOutput {
    execute(arguments, &context.cwd, || context.client())
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

/// Run skills commands with an existing client, using the process working directory.
pub async fn run(arguments: &[String], client: &OperatorClient) -> OperatorOutput {
    execute(arguments, Path::new("."), || Ok(client))
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn execute<C: Borrow<OperatorClient>>(
    arguments: &[String],
    cwd: &Path,
    client: impl FnOnce() -> Result<C, CommandError>,
) -> Result<OperatorOutput, CommandError> {
    if arguments.is_empty() {
        return Ok(OperatorOutput {
            exit: 2,
            stderr: GROUP_HELP.into(),
            ..OperatorOutput::default()
        });
    }

    let mut args = arguments.iter().map(String::as_str).peekable();
    let mut help = false;
    while args.peek().is_some_and(|arg| is_option(arg)) {
        match args.next() {
            Some("--help") => help = true,
            Some("--") | None => break,
            Some(arg) => {
                return Err(unknown_option(
                    arg,
                    &["--help"],
                    GROUP_USAGE,
                    "gobby skills",
                ))
            }
        }
    }
    if help {
        return Ok(stdout(GROUP_HELP.into()));
    }

    let command = args.next();
    let rest = &arguments[arguments.len() - args.len()..];
    match command {
        Some("init") => return Ok(local::init(rest, cwd)),
        Some("new") => return Ok(local::new(rest, cwd)),
        Some("validate") => return Ok(local::validate(rest, cwd)),
        _ => {}
    }

    let client = client()?;
    let client = client.borrow();
    match command {
        Some("list") => match parse_list(args)? {
            Some(options) => list(client, options).await,
            None => Ok(stdout(LIST_HELP.into())),
        },
        Some("show") => show::run(args, client).await,
        Some("doc") => doc::run(args, client).await,
        Some("enable") => mutate::toggle(args, client, true).await,
        Some("disable") => mutate::toggle(args, client, false).await,
        Some(verb @ ("install" | "remove" | "update")) => {
            Ok(lifecycle::run(verb, rest, client).await)
        }
        Some("meta") => mutate::meta(args, client).await,
        Some("hub") => Ok(hubs::run(rest, client).await),
        Some("search") => Ok(hubs::search(rest, client).await),
        Some(command) => Err(usage_error(
            GROUP_USAGE,
            "gobby skills",
            &format!("No such command '{command}'."),
        )),
        None => Err(usage_error(GROUP_USAGE, "gobby skills", "Missing command.")),
    }
}

mod lifecycle;

struct ListOptions<'a> {
    category: Option<&'a str>,
    tags: Option<&'a str>,
    enabled: Option<bool>,
    limit: i64,
    json: bool,
}

fn parse_list<'a>(
    mut args: impl Iterator<Item = &'a str>,
) -> Result<Option<ListOptions<'a>>, CommandError> {
    const COMMAND: &str = "gobby skills list";
    let mut options = ListOptions {
        category: None,
        tags: None,
        enabled: None,
        limit: 50,
        json: false,
    };
    let mut limit = None;
    let mut help = false;
    let mut extra = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--" {
            extra.extend(args);
            break;
        }
        if !is_option(arg) {
            extra.push(arg);
            continue;
        }

        let (option, inline) = split_option(arg);
        match option {
            "--help" | "--enabled" | "--disabled" | "--json" => {
                if inline.is_some() {
                    return Err(CommandError::usage(format!(
                        "Error: Option '{option}' does not take a value."
                    )));
                }
                match option {
                    "--help" => help = true,
                    "--json" => options.json = true,
                    _ => options.enabled = Some(option == "--enabled"),
                }
            }
            "--category" | "-c" | "--tags" | "-t" | "--limit" | "-n" => {
                let value = inline.or_else(|| args.next()).ok_or_else(|| {
                    CommandError::usage(format!("Error: Option '{option}' requires an argument."))
                })?;
                match option {
                    "--category" | "-c" => options.category = Some(value),
                    "--tags" | "-t" => options.tags = Some(value),
                    _ => limit = Some(value),
                }
            }
            _ => return Err(unknown_option(arg, LIST_LONG_OPTIONS, LIST_USAGE, COMMAND)),
        }
    }

    if help {
        return Ok(None);
    }
    if let Some(value) = limit {
        options.limit = value.trim().parse().map_err(|_| {
            usage_error(
                LIST_USAGE,
                COMMAND,
                &format!("Invalid value for '--limit' / '-n': '{value}' is not a valid integer."),
            )
        })?;
    }
    if !extra.is_empty() {
        let arguments = if extra.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(usage_error(
            LIST_USAGE,
            COMMAND,
            &format!("Got unexpected extra {arguments} ({})", extra.join(" ")),
        ));
    }
    Ok(Some(options))
}

fn is_option(value: &str) -> bool {
    value.starts_with('-') && value != "-"
}

fn split_option(arg: &str) -> (&str, Option<&str>) {
    if arg.starts_with("--") {
        return arg
            .split_once('=')
            .map_or((arg, None), |(name, value)| (name, Some(value)));
    }
    if let Some((end, _)) = arg.char_indices().nth(2) {
        return (&arg[..end], Some(&arg[end..]));
    }
    (arg, None)
}

fn unknown_option(arg: &str, long_options: &[&str], usage: &str, command: &str) -> CommandError {
    let (option, inline) = split_option(arg);
    if option == "--help" && inline.is_some() {
        return CommandError::usage("Error: Option '--help' does not take a value.");
    }
    usage_error(usage, command, &no_such_option(option, long_options))
}

fn usage_error(usage: &str, command: &str, message: &str) -> CommandError {
    let message = escape_terminal_text(message);
    CommandError::usage(format!(
        "{usage}\nTry '{command} --help' for help.\n\nError: {message}"
    ))
}

#[derive(Deserialize)]
struct SkillList {
    skills: Vec<Skill>,
}

#[derive(Deserialize)]
struct Skill {
    name: String,
    description: Option<String>,
    enabled: bool,
    version: Option<String>,
    #[serde(default)]
    metadata: Value,
}

impl Skill {
    fn category(&self) -> &Value {
        &self.metadata["skillport"]["category"]
    }

    fn tags(&self) -> &[Value] {
        self.metadata["skillport"]["tags"]
            .as_array()
            .map_or(&[], Vec::as_slice)
    }
}

#[derive(Serialize)]
struct SkillSummary<'a> {
    name: &'a str,
    description: Option<&'a str>,
    enabled: bool,
    version: Option<&'a str>,
    category: &'a Value,
    tags: &'a [Value],
}

async fn list(
    client: &OperatorClient,
    options: ListOptions<'_>,
) -> Result<OperatorOutput, CommandError> {
    let tags = options.tags.filter(|tags| !tags.is_empty());
    let fetch_limit = if tags.is_some() {
        10_000
    } else {
        options.limit
    }
    .to_string();
    let mut query = Vec::with_capacity(3);
    if let Some(category) = options.category.filter(|category| !category.is_empty()) {
        query.push(("category", category));
    }
    if let Some(enabled) = options.enabled {
        query.push(("enabled", if enabled { "true" } else { "false" }));
    }
    query.push(("limit", fetch_limit.as_str()));

    let reply = client
        .request(Method::GET, &["api", "skills"], &query, None, None)
        .await?
        .into_json()?;
    let SkillList { mut skills } = serde_json::from_value(reply)
        .map_err(|_| CommandError::connection("invalid skills list response"))?;

    if let Some(tags) = tags {
        let tags: Vec<&str> = tags
            .split(',')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .collect();
        if !tags.is_empty() {
            skills.retain(|skill| {
                skill
                    .tags()
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|tag| tags.contains(&tag))
            });
            let count = usize::try_from(options.limit.unsigned_abs()).unwrap_or(usize::MAX);
            let end = if options.limit < 0 {
                skills.len().saturating_sub(count)
            } else {
                count
            };
            skills.truncate(end);
        }
    }

    let output = if options.json {
        list_json(&skills)?
    } else {
        list_text(&skills)
    };
    Ok(stdout(output))
}

fn list_json(skills: &[Skill]) -> Result<String, CommandError> {
    let mut output = summaries_json(skills)?;
    output.push('\n');
    Ok(output)
}

/// Python's `json.dumps(..., indent=2)` of each skill's list projection, unterminated.
fn summaries_json(skills: &[Skill]) -> Result<String, CommandError> {
    let summaries: Vec<_> = skills
        .iter()
        .map(|skill| SkillSummary {
            name: &skill.name,
            description: skill.description.as_deref(),
            enabled: skill.enabled,
            version: skill.version.as_deref(),
            category: skill.category(),
            tags: skill.tags(),
        })
        .collect();
    pretty_json(&summaries)
}

/// Python's `json.dumps(value, indent=2)`: two-space indent with ASCII escapes.
fn pretty_json(value: &impl Serialize) -> Result<String, CommandError> {
    serde_json::to_string_pretty(value)
        .map(|pretty| ascii_json(&pretty))
        .map_err(|_| CommandError::connection("could not encode skills as JSON"))
}

/// Escape DEL and non-ASCII characters of encoded JSON as `\uXXXX`, as Python's
/// `ensure_ascii` does. Only JSON string content can contain them.
fn ascii_json(encoded: &str) -> String {
    let mut output = String::with_capacity(encoded.len());
    for character in encoded.chars() {
        if character < '\u{7f}' {
            output.push(character);
        } else {
            for unit in character.encode_utf16(&mut [0; 2]) {
                let _ = write!(output, "\\u{unit:04x}");
            }
        }
    }
    output
}

fn list_text(skills: &[Skill]) -> String {
    if skills.is_empty() {
        return "No skills found.\n".into();
    }
    let mut output = String::new();
    for skill in skills {
        output.push(if skill.enabled { '✓' } else { '✗' });
        output.push(' ');
        output.push_str(&escape_terminal_text(&skill.name));
        if let Some(category) = skill
            .category()
            .as_str()
            .filter(|category| !category.is_empty())
        {
            output.push_str(" [");
            output.push_str(&escape_terminal_text(category));
            output.push(']');
        }
        output.push_str(" - ");
        let description = skill.description.as_deref().unwrap_or_default();
        let end = description
            .char_indices()
            .nth(60)
            .map_or(description.len(), |(end, _)| end);
        output.push_str(&escape_terminal_text(&description[..end]));
        output.push('\n');
    }
    output
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

/// Python's lookup of a skill by name: the first global row. The list route without a
/// project id lists only global rows, and every row is fetched so none is cut off by a
/// page limit.
async fn global_row(client: &OperatorClient, name: &str) -> Result<Option<Value>, CommandError> {
    let reply = client
        .request(
            Method::GET,
            &["api", "skills"],
            &[("limit", "-1")],
            None,
            None,
        )
        .await?
        .into_json()?;
    let Some(Value::Array(skills)) = reply.get("skills") else {
        return Err(CommandError::connection("invalid skills list response"));
    };
    Ok(skills
        .iter()
        .find(|skill| {
            skill.get("name").and_then(Value::as_str) == Some(name)
                && skill.get("project_id").is_none_or(Value::is_null)
        })
        .cloned())
}

mod doc;
mod hubs;
mod local;
mod meta_value;
mod mutate;
mod show;

#[cfg(test)]
mod tests;
