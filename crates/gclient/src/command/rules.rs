//! Dormant operator rule reads, as `gobby rules` prints them (`src/gobby/cli/rules.py`).

use std::path::Path;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::option_suggestion::no_such_option;
use super::CommandError;

#[cfg(test)]
#[path = "../../tests/rules_verb.rs"]
mod tests;

const HELP: &str = "Usage: gobby rules [OPTIONS] COMMAND [ARGS]...

  Manage Gobby rules.

Options:
  --help  Show this message and exit.

Commands:
  audit    Show rule evaluation audit log.
  disable  Disable a rule.
  enable   Enable a rule.
  export   Export rules as YAML.
  import   Import rules from a YAML file.
  list     List rules with optional filters.
  show     Show details of a specific rule.
";
const LIST_HELP: &str = "Usage: gobby rules list [OPTIONS]

  List rules with optional filters.

Options:
  -e, --event TEXT  Filter by event type
  -g, --group TEXT  Filter by group
  --enabled         Show only enabled rules
  --disabled        Show only disabled rules
  --json            Output as JSON
  --help            Show this message and exit.
";
const SHOW_HELP: &str = "Usage: gobby rules show [OPTIONS] NAME

  Show details of a specific rule.

Options:
  --json  Output as JSON
  --help  Show this message and exit.
";
const ENABLE_HELP: &str = "Usage: gobby rules enable [OPTIONS] NAME

  Enable a rule.

Options:
  --help  Show this message and exit.
";
const DISABLE_HELP: &str = "Usage: gobby rules disable [OPTIONS] NAME

  Disable a rule.

Options:
  --help  Show this message and exit.
";
const SUMMARY: &[&str] = &[
    "name",
    "event",
    "group",
    "enabled",
    "priority",
    "source",
    "description",
];
const DETAIL: &[&str] = &[
    "name",
    "event",
    "group",
    "when",
    "match",
    "effects",
    "enabled",
    "priority",
    "source",
    "description",
    "tags",
];

struct Verb {
    help: &'static str,
    /// Short and long spellings of the options that take a value.
    values: &'static [(&'static str, &'static str)],
    switches: &'static [&'static str],
    takes_name: bool,
}

const LIST: Verb = Verb {
    help: LIST_HELP,
    values: &[("-e", "--event"), ("-g", "--group")],
    switches: &["--enabled", "--disabled", "--json"],
    takes_name: false,
};
const SHOW: Verb = Verb {
    help: SHOW_HELP,
    values: &[],
    switches: &["--json"],
    takes_name: true,
};
const ENABLE: Verb = Verb {
    help: ENABLE_HELP,
    values: &[],
    switches: &[],
    takes_name: true,
};
const DISABLE: Verb = Verb {
    help: DISABLE_HELP,
    ..ENABLE
};

#[derive(Default)]
struct Words {
    event: Option<String>,
    group: Option<String>,
    enabled: Option<bool>,
    json: bool,
    name: String,
}

/// Run the dormant rules group using arguments after `rules`.
pub async fn run(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let Some((verb, arguments)) = arguments.split_first() else {
        return refused(HELP.into());
    };
    let result = match verb.as_str() {
        "--help" => Ok(printed(HELP.into())),
        "list" => match LIST.parse(arguments) {
            Ok(words) => list(&words, client).await,
            Err(output) => Ok(output),
        },
        "show" => match SHOW.parse(arguments) {
            Ok(words) => show(&words, cwd, client).await,
            Err(output) => Ok(output),
        },
        "enable" => match ENABLE.parse(arguments) {
            Ok(words) => toggle(&words.name, true, cwd, client).await,
            Err(output) => Ok(output),
        },
        "disable" => match DISABLE.parse(arguments) {
            Ok(words) => toggle(&words.name, false, cwd, client).await,
            Err(output) => Ok(output),
        },
        option if option.starts_with('-') && option != "-" => Ok(match split_option(option) {
            ("--help", Some(_)) => {
                refused("Error: Option '--help' does not take a value.\n".into())
            }
            (option, _) => misused(HELP, &no_such_option(option, &["--help"])),
        }),
        other => Ok(misused(HELP, &format!("No such command '{other}'."))),
    };
    result.unwrap_or_else(OperatorOutput::from_error)
}

impl Verb {
    /// Reads the arguments as Click does. The refusal is the output to print: help, or a
    /// usage error.
    fn parse(&self, arguments: &[String]) -> Result<Words, OperatorOutput> {
        let mut words = Words::default();
        let mut names = Vec::new();
        let mut help = false;
        let mut rest = arguments.iter();
        while let Some(word) = rest.next() {
            if word == "--" {
                names.extend(rest.by_ref().cloned());
                break;
            }
            if word == "-" || !word.starts_with('-') {
                names.push(word.clone());
                continue;
            }
            let (option, attached) = split_option(word);
            let long = self
                .values
                .iter()
                .find(|(short, long)| option == *short || option == *long)
                .map(|(_, long)| *long);
            if let Some(long) = long {
                let Some(value) = attached.map(str::to_owned).or_else(|| rest.next().cloned())
                else {
                    return Err(refused(format!(
                        "Error: Option '{option}' requires an argument.\n"
                    )));
                };
                if long == "--event" {
                    words.event = Some(value);
                } else {
                    words.group = Some(value);
                }
                continue;
            }
            if option != "--help" && !self.switches.contains(&option) {
                let long_options: Vec<&str> = self
                    .values
                    .iter()
                    .map(|(_, long)| *long)
                    .chain(self.switches.iter().copied())
                    .chain(["--help"])
                    .collect();
                return Err(misused(self.help, &no_such_option(option, &long_options)));
            }
            if attached.is_some() {
                return Err(refused(format!(
                    "Error: Option '{option}' does not take a value.\n"
                )));
            }
            match option {
                "--help" => help = true,
                "--json" => words.json = true,
                _ => words.enabled = Some(option == "--enabled"),
            }
        }
        if help {
            return Err(printed(self.help.into()));
        }
        let mut names = names.into_iter();
        if self.takes_name {
            words.name = names
                .next()
                .ok_or_else(|| misused(self.help, "Missing argument 'NAME'."))?;
        }
        let extra: Vec<String> = names.collect();
        if !extra.is_empty() {
            let plural = if extra.len() == 1 { "" } else { "s" };
            let message = format!(
                "Got unexpected extra argument{plural} ({})",
                extra.join(" ")
            );
            return Err(misused(self.help, &message));
        }
        Ok(words)
    }
}

/// `--option=value` and `-ovalue` carry their value with them.
fn split_option(word: &str) -> (&str, Option<&str>) {
    if word.starts_with("--") {
        return word
            .split_once('=')
            .map_or((word, None), |(option, value)| (option, Some(value)));
    }
    match word.char_indices().nth(2) {
        Some((end, _)) => (&word[..end], Some(&word[end..])),
        None => (word, None),
    }
}

async fn list(words: &Words, client: &OperatorClient) -> Result<OperatorOutput, CommandError> {
    let mut query = Vec::new();
    if let Some(event) = &words.event {
        query.push(("event", event.as_str()));
    }
    if let Some(group) = &words.group {
        query.push(("group", group.as_str()));
    }
    if let Some(enabled) = words.enabled {
        query.push(("enabled", if enabled { "true" } else { "false" }));
    }
    let body = client
        .request(Method::GET, &["api", "rules"], &query, None, None)
        .await?
        .into_json()?;
    let rules = body["rules"]
        .as_array()
        .ok_or_else(|| CommandError::connection("invalid rule listing"))?;
    if words.json {
        let rules: Vec<Value> = rules.iter().map(|rule| pick(rule, SUMMARY)).collect();
        return OperatorOutput::json(&json!({"rules": rules, "count": rules.len()}));
    }
    if rules.is_empty() {
        return Ok(printed("No rules found.\n".into()));
    }
    let mut stdout = String::new();
    for rule in rules {
        let status = if rule["enabled"] == true {
            "on "
        } else {
            "off"
        };
        let name = text(&rule["name"]);
        let group = filled(&rule["group"]).map_or(String::new(), |group| format!(" [{group}]"));
        let event = filled(&rule["event"]).unwrap_or_else(|| "?".into());
        let description =
            filled(&rule["description"]).map_or(String::new(), |text| format!(" - {text}"));
        stdout.push_str(&format!(
            "  {status}  {name}{group}  ({event}){description}\n"
        ));
    }
    Ok(printed(stdout))
}

async fn show(
    words: &Words,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    let query: Vec<(&str, &str)> = project
        .iter()
        .map(|project| ("project_id", project.as_str()))
        .collect();
    let reply = client
        .request(
            Method::GET,
            &["api", "rules", &words.name, "detail"],
            &query,
            None,
            None,
        )
        .await?;
    if reply.status == StatusCode::NOT_FOUND {
        return Err(not_found(&words.name));
    }
    let mut body = reply.into_json()?;
    // Python's storage hands every stored object on with sorted keys.
    body.sort_all_objects();
    let rule = &body["rule"];
    if !rule.is_object() {
        return Err(CommandError::connection("invalid rule in daemon response"));
    }
    if words.json {
        return OperatorOutput::json(&pick(rule, DETAIL));
    }
    let mut stdout = format!("Name: {}\n", text(&rule["name"]));
    let mut line = |label: &str, value: String| stdout.push_str(&format!("{label}: {value}\n"));
    if let Some(description) = filled(&rule["description"]) {
        line("Description", description);
    }
    line("Event", text(&rule["event"]));
    if let Some(group) = filled(&rule["group"]) {
        line("Group", group);
    }
    line("Enabled", text(&rule["enabled"]));
    line("Priority", text(&rule["priority"]));
    line("Source", text(&rule["source"]));
    if let Some(when) = filled(&rule["when"]) {
        line("When", when);
    }
    if let Some(tags) = rule["tags"].as_array().filter(|tags| !tags.is_empty()) {
        line("Tags", tags.iter().map(text).collect::<Vec<_>>().join(", "));
    }
    for (label, value) in [("Match", &rule["match"]), ("Effects", &rule["effects"])] {
        if filled(value).is_some() {
            line(
                label,
                OperatorOutput::json(value)?.stdout.trim_end().to_owned(),
            );
        }
    }
    Ok(printed(stdout))
}

async fn toggle(
    name: &str,
    enabled: bool,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    let query: Vec<(&str, &str)> = project
        .iter()
        .map(|project| ("project_id", project.as_str()))
        .collect();
    let reply = client
        .request(
            Method::PUT,
            &["api", "rules", name, "toggle"],
            &query,
            None,
            Some(&json!({"enabled": enabled})),
        )
        .await?;
    match reply.status {
        StatusCode::OK => {
            let done = if enabled { "Enabled" } else { "Disabled" };
            let name = escape_terminal_text(name);
            Ok(printed(format!("{done} rule: {name}\n")))
        }
        StatusCode::NOT_FOUND => Err(not_found(name)),
        status => {
            let mut message = format!("Error toggling rule: HTTP {}", status.as_u16());
            let body = reply.body.unwrap_or_default();
            let reason = filled(&body["detail"])
                .or_else(|| filled(&body["error"]))
                .unwrap_or(reply.text);
            if !reason.is_empty() {
                message.push_str(&format!(": {}", escape_terminal_text(&reason)));
            }
            Err(CommandError { code: 1, message })
        }
    }
}

fn not_found(name: &str) -> CommandError {
    CommandError {
        code: 1,
        message: format!("Rule not found: {}", escape_terminal_text(name)),
    }
}

fn pick(rule: &Value, fields: &[&str]) -> Value {
    fields
        .iter()
        .map(|field| ((*field).to_owned(), rule[*field].clone()))
        .collect()
}

/// A stored value as Python's `str` prints it, escaped for the terminal.
fn text(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => escape_terminal_text(text).into_owned(),
        other => escape_terminal_text(&other.to_string()).into_owned(),
    }
}

/// The text of a value Python counts as true.
fn filled(value: &Value) -> Option<String> {
    let empty = match value {
        Value::Null | Value::Bool(false) => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        Value::Bool(true) | Value::Number(_) => false,
    };
    (!empty).then(|| text(value))
}

fn printed(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn refused(stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit: 2,
        stderr,
        ..OperatorOutput::default()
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
    let message = escape_terminal_text(message);
    refused(format!(
        "{usage}\nTry '{command} --help' for help.\n\nError: {message}\n"
    ))
}
