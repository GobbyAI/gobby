//! The session message command reads the daemon's flat transcript window.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::Path;

use reqwest::Method;
use serde_json::Value;
use uuid::Uuid;

use super::{
    choice, escape_terminal_text, lookup_row, stdout, CommandError, OperatorClient, OperatorOutput,
};
use crate::command::click::{Click, ValueOption};

const CLICK: Click<'static> = Click {
    command: "sessions messages",
    usage: "Usage: gobby sessions messages [OPTIONS] SESSION_ID\n",
};
const HELP: &str = "\n  Show messages for a session.\n\nOptions:\n  -n, --limit INTEGER RANGE         Max messages to show  [x>=1]\n  -r, --role [user|assistant|tool]  Filter by role\n  -o, --offset INTEGER              Skip first N messages\n  --json                            Output as JSON\n  --help                            Show this message and exit.\n";
const OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--limit",
        short: Some("-n"),
    },
    ValueOption {
        long: "--role",
        short: Some("-r"),
    },
    ValueOption {
        long: "--offset",
        short: Some("-o"),
    },
];

struct Options<'a> {
    reference: &'a str,
    limit: i64,
    offset: i64,
    role: Option<&'a str>,
    json: bool,
}

fn parse(arguments: &[String]) -> Result<Options<'_>, OperatorOutput> {
    let parsed = CLICK.parse(arguments, &["--json"], OPTIONS)?;
    if parsed.has("--help") {
        return Err(CLICK.help(HELP));
    }
    let limit = integer(
        parsed.value("--limit"),
        50,
        "'--limit' / '-n'",
        "integer range",
    )?;
    if limit < 1 {
        return Err(CLICK.usage_error(&format!(
            "Invalid value for '--limit' / '-n': {limit} is not in the range x>=1."
        )));
    }
    let role = parsed
        .value("--role")
        .map(|role| choice(role, &["user", "assistant", "tool"], "'--role' / '-r'"))
        .transpose()
        .map_err(|error| CLICK.usage_error(&error))?;
    let offset = integer(parsed.value("--offset"), 0, "'--offset' / '-o'", "integer")?;
    CLICK.exact_positions(&parsed.positions, &["SESSION_ID"])?;
    Ok(Options {
        reference: parsed.positions[0],
        limit,
        offset,
        role,
        json: parsed.has("--json"),
    })
}

fn integer(
    value: Option<&str>,
    default: i64,
    flags: &str,
    kind: &str,
) -> Result<i64, OperatorOutput> {
    value.map_or(Ok(default), |value| {
        value.trim().parse().map_err(|_| {
            CLICK.usage_error(&format!(
                "Invalid value for {flags}: '{value}' is not a valid {kind}."
            ))
        })
    })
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
    read(&options, cwd, client)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn read(
    options: &Options<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = client.resolve_project(cwd, None).await?;
    let Some(row) = lookup_row(options.reference, project.as_deref(), client).await? else {
        return Ok(OperatorOutput {
            exit: 1,
            ..OperatorOutput::default()
        });
    };
    let id = row["id"]
        .as_str()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| CommandError::connection("session lookup returned an invalid session ID"))?
        .to_string();
    let limit = options.limit.to_string();
    let offset = options.offset.to_string();
    let mut query = vec![
        ("flat", "true"),
        ("limit", limit.as_str()),
        ("offset", offset.as_str()),
    ];
    if let Some(role) = options.role {
        query.push(("role", role));
    }
    let reply = client
        .request(
            Method::GET,
            &["api", "sessions", &id, "messages"],
            &query,
            project.as_deref(),
            None,
        )
        .await?
        .into_json()?;
    let rows = &reply["messages"];
    let messages = rows.as_array().ok_or_else(invalid_reply)?;
    if reply["format"] != "flat" || reply["status"] != "success" {
        return Err(invalid_reply());
    }
    if options.json {
        OperatorOutput::json(rows)
    } else {
        let total = reply["total_count"].as_u64().ok_or_else(invalid_reply)?;
        render(&id[..12], messages, total).map(stdout)
    }
}

fn invalid_reply() -> CommandError {
    CommandError::connection("invalid session messages response")
}

fn render(session: &str, rows: &[Value], total: u64) -> Result<String, CommandError> {
    if rows.is_empty() {
        return Ok("No messages found.\n".to_owned());
    }
    let mut output = format!(
        "Messages for session {session} ({}/{total}):\n\n",
        rows.len()
    );
    for row in rows {
        let role = row["role"].as_str().ok_or_else(invalid_reply)?;
        let index = row["message_index"].as_u64().ok_or_else(invalid_reply)?;
        let icon = match role {
            "user" => "👤",
            "assistant" => "🤖",
            "tool" => "🔧",
            _ => "?",
        };
        let content = match row["tool_name"].as_str().filter(|name| !name.is_empty()) {
            Some(name) => Cow::Borrowed(name),
            None => truncate(match &row["content"] {
                Value::Null => Cow::Borrowed(""),
                Value::String(content) => Cow::Borrowed(content),
                value => Cow::Owned(value.to_string()),
            }),
        };
        let _ = writeln!(
            output,
            "{icon} [{index}] {}: {}",
            escape_terminal_text(role),
            escape_terminal_text(&content)
        );
    }
    Ok(output)
}

fn truncate(content: Cow<'_, str>) -> Cow<'_, str> {
    if content.chars().nth(200).is_none() {
        return content;
    }
    let prefix: String = content.chars().take(197).collect();
    Cow::Owned(format!("{prefix}..."))
}
