//! The dormant `gobby observations` operator verb.

use std::fmt::Write;

use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;
use super::CommandError;

const GROUP: Click<'static> = Click {
    command: "observations",
    usage: "Usage: gobby observations [OPTIONS] COMMAND [ARGS]...\n",
};
const LIST: Click<'static> = Click {
    command: "observations list",
    usage: "Usage: gobby observations list [OPTIONS]\n",
};
const GROUP_HELP: &str = "\n  Inspect unmodeled transcript observations.\n\n\
Options:\n  --help  Show this message and exit.\n\n\
Commands:\n  list  List unmodeled observations sorted by count.\n";
const LIST_HELP: &str = concat!(
    "\n  List unmodeled observations sorted by count.\n\nOptions:\n",
    "  --source TEXT          Filter by transcript source\n",
    "  --kind TEXT            Filter by observation kind\n",
    "  --limit INTEGER RANGE  [default: 50; 1<=x<=500]\n",
    "  --json                 Output as JSON\n",
    "  --help                 Show this message and exit.\n",
);
const LIST_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--source",
        short: None,
    },
    ValueOption {
        long: "--kind",
        short: None,
    },
    ValueOption {
        long: "--limit",
        short: None,
    },
];

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (command, arguments) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if command != "list" {
        return GROUP.unknown_command(command);
    }
    let arguments = match LIST.parse(arguments, &["--json"], LIST_OPTIONS) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if arguments.has("--help") {
        return LIST.help(LIST_HELP);
    }
    let limit = match parse_limit(arguments.value("--limit")) {
        Ok(limit) => limit,
        Err(output) => return output,
    };
    if let Err(output) = LIST.exact_positions(&arguments.positions, &[]) {
        return output;
    }
    let client = match context.client() {
        Ok(client) => client,
        Err(error) => return OperatorOutput::from_error(error),
    };
    list(
        &client,
        arguments.value("--source"),
        arguments.value("--kind"),
        limit,
        arguments.has("--json"),
    )
    .await
    .unwrap_or_else(OperatorOutput::from_error)
}

fn parse_limit(value: Option<&str>) -> Result<u16, OperatorOutput> {
    let Some(raw) = value else { return Ok(50) };
    match raw.trim().parse::<i64>() {
        Ok(limit @ 1..=500) => Ok(limit as u16),
        Ok(limit) => Err(LIST.usage_error(&format!(
            "Invalid value for '--limit': {limit} is not in the range 1<=x<=500."
        ))),
        Err(_) => Err(LIST.usage_error(&format!(
            "Invalid value for '--limit': {} is not a valid integer range.",
            python_repr(raw),
        ))),
    }
}

#[derive(Deserialize, Serialize)]
struct ObservationList {
    count_semantics: String,
    observations: Vec<Observation>,
}

// Declaration order preserves the recorded Python `sort_keys=True` output.
#[derive(Deserialize, Serialize)]
struct Observation {
    count: i64,
    example_session_id: Option<String>,
    first_seen_at: String,
    kind: String,
    last_seen_at: String,
    name: String,
    sample_hash: String,
    sample_keys: Vec<String>,
    server_name: String,
    source: String,
    tool_type: String,
}

async fn list(
    client: &OperatorClient,
    source: Option<&str>,
    kind: Option<&str>,
    limit: u16,
    json: bool,
) -> Result<OperatorOutput, CommandError> {
    let limit = limit.to_string();
    let mut query = vec![("limit", limit.as_str())];
    if let Some(source) = source {
        query.push(("source", source));
    }
    if let Some(kind) = kind {
        query.push(("kind", kind));
    }
    let reply = client
        .request(
            Method::GET,
            &["api", "observations", "unmodeled"],
            &query,
            None,
            None,
        )
        .await?;
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    render(reply.into_json()?, json)
}

fn render(payload: Value, json: bool) -> Result<OperatorOutput, CommandError> {
    let list: ObservationList = serde_json::from_value(payload)
        .map_err(|_| CommandError::connection("daemon returned invalid observations"))?;
    if json {
        let value = serde_json::to_value(&list)
            .map_err(|_| CommandError::connection("could not encode observations as JSON"))?;
        return OperatorOutput::json(&value);
    }

    let mut stdout = format!(
        "Count semantics: {}\n",
        escape_terminal_text(&list.count_semantics)
    );
    if list.observations.is_empty() {
        stdout.push_str("No unmodeled observations found.\n");
    }
    for row in &list.observations {
        append_row(&mut stdout, row);
    }
    Ok(OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    })
}

fn append_row(stdout: &mut String, row: &Observation) {
    let _ = write!(
        stdout,
        "{:>6} {} {}:{}",
        row.count,
        escape_terminal_text(&row.source),
        escape_terminal_text(&row.kind),
        escape_terminal_text(&row.name),
    );
    let mut tool_bits = Vec::with_capacity(2);
    if !row.server_name.is_empty() {
        tool_bits.push(format!("server={}", escape_terminal_text(&row.server_name)));
    }
    if !row.tool_type.is_empty() {
        tool_bits.push(format!("type={}", escape_terminal_text(&row.tool_type)));
    }
    if !tool_bits.is_empty() {
        let _ = write!(stdout, " ({})", tool_bits.join(", "));
    }
    let _ = writeln!(
        stdout,
        "\n       last_seen={} example_session={}",
        escape_terminal_text(&row.last_seen_at),
        escape_terminal_text(row.example_session_id.as_deref().unwrap_or("None")),
    );
    let _ = write!(
        stdout,
        "       sample_hash={} sample_keys=",
        escape_terminal_text(&row.sample_hash)
    );
    for (index, key) in row.sample_keys.iter().enumerate() {
        if index != 0 {
            stdout.push_str(", ");
        }
        stdout.push_str(&escape_terminal_text(key));
    }
    stdout.push('\n');
}
