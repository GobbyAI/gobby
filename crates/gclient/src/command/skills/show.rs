//! `gobby skills show NAME [--json]`: one global skill by name, as Python prints it.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    ascii_json, global_row, is_option, pretty_json, split_option, stdout, unknown_option,
    usage_error,
};
use crate::command::operator::{
    escape_terminal_multiline, escape_terminal_text, OperatorClient, OperatorOutput,
};
use crate::command::CommandError;

const COMMAND: &str = "gobby skills show";
const USAGE: &str = "Usage: gobby skills show [OPTIONS] NAME";
const HELP: &str = concat!(
    "Usage: gobby skills show [OPTIONS] NAME\n",
    "\n  Show details of a specific skill.\n\nOptions:\n",
    "  --json  Output as JSON\n",
    "  --help  Show this message and exit.\n",
);

pub(super) async fn run<'a>(
    args: impl Iterator<Item = &'a str>,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let Some((name, json)) = parse(args)? else {
        return Ok(stdout(HELP.into()));
    };
    let found = global_row(client, name)
        .await?
        .map(serde_json::from_value::<Row>)
        .transpose()
        .map_err(|_| CommandError::connection("invalid skills list response"))?;
    match (found.as_ref(), json) {
        (Some(skill), true) => {
            let mut output = pretty_json(&skill.projection())?;
            output.push('\n');
            Ok(stdout(output))
        }
        (Some(skill), false) => Ok(stdout(text(skill))),
        (None, true) => {
            let name = serde_json::to_string(name)
                .map_err(|_| CommandError::connection("could not encode skills as JSON"))?;
            Ok(not_found(format!(
                "{{\"error\": \"Skill not found\", \"name\": {}}}\n",
                ascii_json(&name)
            )))
        }
        (None, false) => Ok(not_found(format!(
            "Skill not found: {}\n",
            escape_terminal_text(name)
        ))),
    }
}

fn parse<'a>(
    mut args: impl Iterator<Item = &'a str>,
) -> Result<Option<(&'a str, bool)>, CommandError> {
    let mut help = false;
    let mut json = false;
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
        let (option, inline) = split_option(arg);
        match option {
            "--help" | "--json" if inline.is_some() => {
                return Err(CommandError::usage(format!(
                    "Error: Option '{option}' does not take a value."
                )));
            }
            "--help" => help = true,
            "--json" => json = true,
            _ => return Err(unknown_option(arg, &["--help", "--json"], USAGE, COMMAND)),
        }
    }
    if help {
        return Ok(None);
    }
    match positional.as_slice() {
        [] => Err(usage_error(USAGE, COMMAND, "Missing argument 'NAME'.")),
        [name] => Ok(Some((name, json))),
        [_, extra @ ..] => {
            let arguments = if extra.len() == 1 {
                "argument"
            } else {
                "arguments"
            };
            Err(usage_error(
                USAGE,
                COMMAND,
                &format!("Got unexpected extra {arguments} ({})", extra.join(" ")),
            ))
        }
    }
}

fn not_found(stdout: String) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stdout,
        ..OperatorOutput::default()
    }
}

#[derive(Deserialize)]
struct Row {
    name: String,
    description: Option<String>,
    content: Option<String>,
    version: Option<String>,
    license: Option<String>,
    enabled: bool,
    source_type: Option<String>,
    source_path: Option<String>,
    compatibility: Option<String>,
    #[serde(default)]
    metadata: Value,
}

/// Python's `skills show --json` keys, in its order.
#[derive(Serialize)]
struct Projection<'a> {
    name: &'a str,
    description: Option<&'a str>,
    version: Option<&'a str>,
    license: Option<&'a str>,
    enabled: bool,
    source_type: Option<&'a str>,
    source_path: Option<&'a str>,
    compatibility: Option<&'a str>,
    content: Option<&'a str>,
    category: &'a Value,
    tags: &'a [Value],
}

impl Row {
    fn projection(&self) -> Projection<'_> {
        let skillport = &self.metadata["skillport"];
        Projection {
            name: &self.name,
            description: self.description.as_deref(),
            version: self.version.as_deref(),
            license: self.license.as_deref(),
            enabled: self.enabled,
            source_type: self.source_type.as_deref(),
            source_path: self.source_path.as_deref(),
            compatibility: self.compatibility.as_deref(),
            content: self.content.as_deref(),
            category: &skillport["category"],
            tags: skillport["tags"].as_array().map_or(&[], Vec::as_slice),
        }
    }
}

/// Python's text layout: optional lines only when their value is non-empty.
fn text(skill: &Row) -> String {
    let mut output = format!("Name: {}\n", escape_terminal_text(&skill.name));
    let description = skill.description.as_deref().unwrap_or("None");
    output.push_str(&format!(
        "Description: {}\n",
        escape_terminal_text(description)
    ));
    let optional = [("Version", &skill.version), ("License", &skill.license)];
    for (label, value) in optional {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            output.push_str(&format!("{label}: {}\n", escape_terminal_text(value)));
        }
    }
    let enabled = if skill.enabled { "True" } else { "False" };
    output.push_str(&format!("Enabled: {enabled}\n"));
    let optional = [("Source", &skill.source_type), ("Path", &skill.source_path)];
    for (label, value) in optional {
        if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
            output.push_str(&format!("{label}: {}\n", escape_terminal_text(value)));
        }
    }
    output.push_str("\nContent:\n");
    output.push_str(&"-".repeat(40));
    output.push('\n');
    output.push_str(&escape_terminal_multiline(
        skill.content.as_deref().unwrap_or_default(),
    ));
    output.push('\n');
    output
}
