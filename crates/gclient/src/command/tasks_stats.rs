//! Dormant `tasks stats`: one project's task counts (`task_stats_impl` in
//! `cli/tasks/_crud_listing.py`), read from the native `get_task_stats` tool.

use std::cmp::Reverse;
use std::path::Path;

use reqwest::Method;
use serde_json::{Map, Value};

use super::listing::{click_error, click_usage, split_option};
use super::{escape_terminal_text, OperatorClient, OperatorOutput};
use crate::command::option_suggestion::no_such_option;
use crate::command::CommandError;

const STATS_TOOL: &[&str] = &["api", "mcp", "gobby-tasks-ops", "tools", "get_task_stats"];
const PRIORITIES: [(&str, &str); 6] = [
    ("critical", "Critical"),
    ("high", "High"),
    ("medium", "Medium"),
    ("low", "Low"),
    ("backlog", "Backlog"),
    ("other", "Other"),
];
/// Python's top-level counts after the three maps, in its key order.
const COUNTS: [&str; 6] = [
    "claimed",
    "unclaimed",
    "closed",
    "escalated",
    "ready",
    "blocked",
];

struct Options<'a> {
    project: Option<&'a str>,
    json: bool,
}

/// The reply's counts, every one a non-negative integer.
struct Stats {
    total: u64,
    by_state: Vec<(String, u64)>,
    by_priority: [u64; 6],
    by_type: Vec<(String, u64)>,
    counts: [u64; 6],
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let options = match parse(arguments) {
        Ok(options) => options,
        Err(output) => return output,
    };
    stats(options, cwd, client)
        .await
        .unwrap_or_else(|mut error| {
            error.message = escape_terminal_text(&error.message).into_owned();
            OperatorOutput::from_error(error)
        })
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let mut options = Options {
        project: None,
        json: false,
    };
    let mut arguments = arguments.iter().map(String::as_str);
    while let Some(argument) = arguments.next() {
        if argument == "--" {
            if let Some(extra) = arguments.next() {
                return Err(usage(&format!("Got unexpected extra argument ({extra})")));
            }
            break;
        }
        let (flag, attached) = split_option(argument);
        match flag {
            "--project" | "-p" => {
                options.project = Some(attached.or_else(|| arguments.next()).ok_or_else(|| {
                    click_error(&format!("Option '{flag}' requires an argument."))
                })?);
            }
            "--json" | "--help" if attached.is_some() => {
                return Err(click_error(&format!(
                    "Option '{flag}' does not take a value."
                )));
            }
            "--json" => options.json = true,
            "--help" => return Err(help()),
            _ if flag.starts_with('-') && flag != "-" => {
                let long_options = &["--help", "--json", "--project"];
                return Err(usage(&no_such_option(flag, long_options)));
            }
            _ => return Err(usage(&format!("Got unexpected extra argument ({flag})"))),
        }
    }
    Ok(options)
}

fn usage(message: &str) -> OperatorOutput {
    click_usage("stats", message)
}

fn help() -> OperatorOutput {
    OperatorOutput {
        stdout: concat!(
            "Usage: gobby tasks stats [OPTIONS]\n\n",
            "  Show task statistics.\n\n",
            "Options:\n",
            "  -p, --project TEXT  Filter by project (name or UUID)\n",
            "  --json              Output as JSON\n",
            "  --help              Show this message and exit.\n",
        )
        .to_owned(),
        ..OperatorOutput::default()
    }
}

async fn stats(
    options: Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    // Python counts every project when none resolves; the native tool reads one.
    let Some(project) = client.resolve_project(cwd, options.project).await? else {
        return Ok(usage(
            "No project found; pass -p/--project or run inside a project.",
        ));
    };
    let arguments = serde_json::json!({"project": project});
    let mut reply = client
        .request(
            Method::POST,
            STATS_TOOL,
            &[],
            Some(&project),
            Some(&arguments),
        )
        .await?
        .into_json()?;
    if reply["success"] != true {
        return Err(CommandError {
            code: 1,
            message: reply["error"]
                .as_str()
                .unwrap_or("task stats failed")
                .to_owned(),
        });
    }
    let stats = Stats::read(&reply["result"].take())
        .ok_or_else(|| CommandError::connection("invalid task stats response"))?;
    if options.json {
        OperatorOutput::json(&stats.python_shape())
    } else {
        Ok(OperatorOutput {
            stdout: stats.text(),
            ..OperatorOutput::default()
        })
    }
}

impl Stats {
    fn read(result: &Value) -> Option<Self> {
        let count = |key: &str| result.get(key)?.as_u64();
        let mut by_state = named_counts(result.get("by_state")?)?;
        by_state.sort_by(|left, right| left.0.cmp(&right.0));
        let by_priority = result.get("by_priority")?;
        let mut priorities = [0; 6];
        for (slot, (key, _)) in priorities.iter_mut().zip(PRIORITIES) {
            *slot = by_priority.get(key)?.as_u64()?;
        }
        let mut counts = [0; 6];
        for (slot, key) in counts.iter_mut().zip(COUNTS) {
            *slot = count(key)?;
        }
        Some(Self {
            total: count("total")?,
            by_state,
            by_priority: priorities,
            by_type: named_counts(result.get("by_type")?)?,
            counts,
        })
    }

    /// Python's key order: states by name, priorities fixed, types as the reply orders them.
    fn python_shape(&self) -> Value {
        let named = |pairs: &[(String, u64)]| {
            Value::Object(
                pairs
                    .iter()
                    .map(|(name, count)| (name.clone(), Value::from(*count)))
                    .collect(),
            )
        };
        let mut shape = Map::new();
        shape.insert("total".into(), self.total.into());
        shape.insert("by_state".into(), named(&self.by_state));
        shape.insert(
            "by_priority".into(),
            Value::Object(
                PRIORITIES
                    .iter()
                    .zip(self.by_priority)
                    .map(|((key, _), count)| ((*key).to_owned(), count.into()))
                    .collect(),
            ),
        );
        shape.insert("by_type".into(), named(&self.by_type));
        for (key, count) in COUNTS.iter().zip(self.counts) {
            shape.insert((*key).to_owned(), count.into());
        }
        Value::Object(shape)
    }

    fn text(&self) -> String {
        let [claimed, unclaimed, _, _, ready, blocked] = self.counts;
        let mut text = format!("Task Statistics:\n  Total: {}\n\n  By State:\n", self.total);
        for (name, count) in &self.by_state {
            text.push_str(&format!(
                "    {}: {count}\n",
                escape_terminal_text(&title(name))
            ));
        }
        text.push_str(&format!(
            "\n  Claimed: {claimed}\n  Unclaimed Active: {unclaimed}\n\n  Ready (no blockers): {ready}\n  Blocked: {blocked}\n\n"
        ));
        for ((_, label), count) in PRIORITIES.iter().zip(self.by_priority) {
            text.push_str(&format!("  {label} Priority: {count}\n"));
        }
        if !self.by_type.is_empty() {
            let mut by_type: Vec<_> = self.by_type.iter().collect();
            // Stable, as Python's `sorted`: equal counts keep the reply's order.
            by_type.sort_by_key(|(_, count)| Reverse(*count));
            text.push_str("\n  By Type:\n");
            for (name, count) in by_type {
                text.push_str(&format!("    {}: {count}\n", escape_terminal_text(name)));
            }
        }
        text
    }
}

fn named_counts(value: &Value) -> Option<Vec<(String, u64)>> {
    value
        .as_object()?
        .iter()
        .map(|(name, count)| Some((name.clone(), count.as_u64()?)))
        .collect()
}

/// Python's `name.replace('_', ' ').title()`.
fn title(name: &str) -> String {
    let mut titled = String::with_capacity(name.len());
    let mut after_letter = false;
    for character in name.chars().map(|c| if c == '_' { ' ' } else { c }) {
        if character.is_alphabetic() {
            if after_letter {
                titled.extend(character.to_lowercase());
            } else {
                titled.extend(character.to_uppercase());
            }
            after_letter = true;
        } else {
            titled.push(character);
            after_letter = false;
        }
    }
    titled
}
