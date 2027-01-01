//! Dormant operator commands for session feedback and review runs.

use std::fmt::Write;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

use super::click::{Arguments, Click, ValueOption};
use super::operator::{
    escape_terminal_multiline, escape_terminal_text, status_error, OperatorClient, OperatorOutput,
    OperatorReply,
};
use super::operator_dispatch::OperatorContext;
use super::rollback::python_repr;

const GROUP: Click<'static> = Click {
    command: "feedback",
    usage: "Usage: gobby feedback [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = concat!(
    "\n  Session-feedback review loop.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n",
    "  digest        Print the digest of the latest (or given) review run.\n",
    "  list          List submitted feedback entries, newest first.\n",
    "  observations  Read one page of the frozen review batch.\n",
    "  results       Read accepted findings and their recorded task outcomes.\n",
    "  review        Run one feedback review pass in the daemon and print its...\n",
    "  status        Show the unreviewed backlog, the latest review run and...\n",
);
const DIGEST_OPTIONS: &[ValueOption] = &[option("--run-id")];
const PAGE_OPTIONS: &[ValueOption] = &[option("--offset"), option("--limit")];
const LIST_OPTIONS: &[ValueOption] = &[
    option("--limit"),
    option("--kind"),
    option("--frequency"),
    option("--disposition"),
];
const LIST_FILTERS: &[(&str, &[&str])] = &[
    (
        "--kind",
        &[
            "friction",
            "bug",
            "noise",
            "surprise",
            "missing-affordance",
            "useful",
            "other",
        ],
    ),
    ("--frequency", &["once", "repeated", "always"]),
    (
        "--disposition",
        &["worked-around", "filed-task", "fixed", "escalated", "noted"],
    ),
];
const DIGEST_HELP: &str = concat!(
    "\n  Print the digest of the latest (or given) review run.\n\nOptions:\n",
    "  --run-id TEXT  Run to print (default: the latest run)\n",
    "  --help         Show this message and exit.\n",
);
const LIST_HELP: &str = concat!(
    "\n  List submitted feedback entries, newest first.\n\nOptions:\n",
    "  --limit INTEGER RANGE           [1<=x<=100]\n",
    "  --unreviewed                    Only rows no review run has consumed\n",
    "  --kind [friction|bug|noise|surprise|missing-affordance|useful|other]\n",
    "  --frequency [once|repeated|always]\n",
    "  --disposition [worked-around|filed-task|fixed|escalated|noted]\n",
    "  --json                          Print the raw daemon response\n",
    "  --help                          Show this message and exit.\n",
);
const PAGE_HELP: &str = concat!(
    "\nOptions:\n  --offset INTEGER RANGE  [x>=0]\n",
    "  --limit INTEGER RANGE   [1<=x<=100]\n  --help                  Show this message and exit.\n",
);
const STATUS_HELP: &str = concat!(
    "\n  Show the unreviewed backlog, the latest review run and the review schedule.\n\nOptions:\n",
    "  --json  Print the raw daemon response\n  --help  Show this message and exit.\n",
);
const REVIEW_HELP: &str = concat!(
    "\n  Run one feedback review pass in the daemon and print its digest.\n\nOptions:\n",
    "  --dry-run  Distill and render the digest without filing tasks or marking rows\n",
    "             reviewed\n",
    "  --help     Show this message and exit.\n",
);

const fn option(long: &'static str) -> ValueOption {
    ValueOption { long, short: None }
}

enum Verb {
    Digest,
    Entries,
    Page { section: &'static str },
    Review,
    Status,
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_verb(arguments, context)
        .await
        .unwrap_or_else(|output| output)
}

async fn run_verb(
    arguments: &[String],
    context: &OperatorContext,
) -> Result<OperatorOutput, OperatorOutput> {
    let (command, tail) = GROUP.subcommand(arguments, GROUP_HELP)?;
    let (verb, description, switches, values) = match command {
        "digest" => (Verb::Digest, DIGEST_HELP, &[][..], DIGEST_OPTIONS),
        "list" => (
            Verb::Entries,
            LIST_HELP,
            &["--json", "--unreviewed"][..],
            LIST_OPTIONS,
        ),
        "observations" => (
            Verb::Page {
                section: "observations",
            },
            "\n  Read one page of the frozen review batch.\n",
            &[][..],
            PAGE_OPTIONS,
        ),
        "results" => (
            Verb::Page { section: "results" },
            "\n  Read accepted findings and their recorded task outcomes.\n",
            &[][..],
            PAGE_OPTIONS,
        ),
        "review" => (Verb::Review, REVIEW_HELP, &["--dry-run"][..], &[][..]),
        "status" => (Verb::Status, STATUS_HELP, &["--json"][..], &[][..]),
        _ => return Err(GROUP.unknown_command(command)),
    };
    let positionals = match verb {
        Verb::Page { .. } => &["RUN_ID"][..],
        _ => &[][..],
    };
    let command = format!("feedback {command}");
    let usage = if positionals.is_empty() {
        format!("Usage: gobby {command} [OPTIONS]\n")
    } else {
        format!("Usage: gobby {command} [OPTIONS] RUN_ID\n")
    };
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let args = click.parse(tail, switches, values)?;
    if args.has("--help") {
        let help = if positionals.is_empty() {
            description.to_owned()
        } else {
            format!("{description}{PAGE_HELP}")
        };
        return Ok(click.help(&help));
    }
    click.exact_positions(&args.positions, positionals)?;
    match verb {
        Verb::Digest => digest(context, args.value("--run-id")).await,
        Verb::Entries => entries(context, &click, &args).await,
        Verb::Page { section } => page(context, &click, &args, section).await,
        Verb::Review => review(context, args.has("--dry-run")).await,
        Verb::Status => status(context, args.has("--json")).await,
    }
}

async fn request(
    context: &OperatorContext,
    path: &[&str],
    query: &[(&str, &str)],
) -> Result<Value, OperatorOutput> {
    let client = context.client().map_err(|error| failure(&error.message))?;
    let reply = client
        .request_with_deadline(
            Method::GET,
            path,
            query,
            None,
            None,
            Duration::from_secs(30),
        )
        .await
        .map_err(|error| failure(&format!("Could not reach daemon: {}", error.message)))?;
    response_body(reply)
}

fn response_body(reply: OperatorReply) -> Result<Value, OperatorOutput> {
    if reply.status.is_server_error() {
        return Err(failure(&status_error(reply.status)));
    }
    if reply.status.is_client_error() {
        let detail = reply.body.as_ref().and_then(|body| {
            ["detail", "error", "message"].iter().find_map(|key| {
                body.get(*key)
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
            })
        });
        return Err(failure(&detail.map_or_else(
            || format!("Daemon returned HTTP {}", reply.status.as_u16()),
            str::to_owned,
        )));
    }
    let body = reply
        .body
        .ok_or_else(|| failure("Daemon returned invalid JSON"))?;
    if !body.is_object() {
        return Err(failure("Daemon returned an unexpected response"));
    }
    Ok(body)
}

async fn start_review(context: &OperatorContext, dry_run: bool) -> Result<Value, OperatorOutput> {
    const UNAVAILABLE: &str = "feedback review service is unavailable";
    let client = context.client().map_err(|error| failure(&error.message))?;
    let response = client
        .send(
            Method::POST,
            &["api", "feedback", "review"],
            &[],
            None,
            Some(&json!({"dry_run": dry_run})),
            Duration::from_secs(1860),
        )
        .await
        .map_err(|error| failure(&format!("Could not reach daemon: {}", error.message)))?;
    let status = response.status();
    if status == StatusCode::SERVICE_UNAVAILABLE {
        let unavailable = OperatorClient::bounded_reply(response)
            .await
            .ok()
            .and_then(|reply| reply.body)
            .is_some_and(|body| body["detail"] == UNAVAILABLE);
        return Err(if unavailable {
            failure(UNAVAILABLE)
        } else {
            failure(&status_error(status))
        });
    }
    let reply = OperatorClient::read_reply(response)
        .await
        .map_err(|error| failure(&format!("Could not reach daemon: {}", error.message)))?;
    response_body(reply)
}

async fn review(
    context: &OperatorContext,
    dry_run: bool,
) -> Result<OperatorOutput, OperatorOutput> {
    let started = start_review(context, dry_run).await?;
    if started["status"] == "no_rows" {
        return Ok(stdout("No unreviewed feedback rows.\n".to_owned()));
    }

    let id = started["run_id"].as_str().unwrap_or_default();
    let mut output = format!("Review run: {}\n", escape_terminal_text(id));
    if dry_run {
        output.push_str("Dry run — no tasks filed, no rows marked reviewed.\n");
    }
    for (label, field) in [
        ("Rows considered", "rows_considered"),
        ("Tasks filed", "tasks_filed"),
        ("Deduplicated", "deduplicated"),
    ] {
        let value = started.get(field).map_or_else(|| "0".to_owned(), display);
        let _ = writeln!(output, "{label}: {value}");
    }
    if !id.is_empty() {
        let run = match request(context, &["api", "feedback", "review", id], &[]).await {
            Ok(run) => run,
            Err(mut error) => {
                error.stdout = output;
                return Err(error);
            }
        };
        let markdown = digest_markdown(&run["run"]);
        let _ = writeln!(output, "\n{}", escape_terminal_multiline(markdown));
    }
    Ok(stdout(output))
}

async fn digest(
    context: &OperatorContext,
    id: Option<&str>,
) -> Result<OperatorOutput, OperatorOutput> {
    let id = id.filter(|id| !id.is_empty()).unwrap_or("latest");
    let body = request(context, &["api", "feedback", "review", id], &[]).await?;
    let run = body
        .get("run")
        .filter(|run| run.is_object())
        .ok_or_else(|| failure("daemon did not return a review run"))?;
    let mut output = format!(
        "Review run: {}\nStatus: {}  Dry run: {}  Rows: {}\n",
        display(&run["id"]),
        display(&run["status"]),
        display(&run["dry_run"]),
        display(&run["rows_considered"])
    );
    if let Some(error) = run["error"].as_str().filter(|text| !text.is_empty()) {
        let _ = writeln!(output, "Error: {}", escape_terminal_text(error));
    }
    let _ = writeln!(
        output,
        "\n{}",
        escape_terminal_multiline(digest_markdown(run))
    );
    Ok(stdout(output))
}

fn digest_markdown(run: &Value) -> &str {
    run["digest_md"]
        .as_str()
        .filter(|text| !text.is_empty())
        .unwrap_or("(no digest recorded)")
}

async fn entries(
    context: &OperatorContext,
    click: &Click<'_>,
    args: &Arguments<'_>,
) -> Result<OperatorOutput, OperatorOutput> {
    let limit = integer(click, args, "--limit", 50, 1, Some(100))?.to_string();
    let mut query = vec![("limit", limit.as_str())];
    if args.has("--unreviewed") {
        query.push(("unreviewed", "true"));
    }
    for &(name, choices) in LIST_FILTERS {
        if let Some(value) = args.value(name) {
            if !choices.contains(&value) {
                let choices = choices
                    .iter()
                    .map(|choice| python_repr(choice))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(click.usage_error(&format!(
                    "Invalid value for '{name}': {} is not one of {choices}.",
                    python_repr(value)
                )));
            }
            query.push((&name[2..], value));
        }
    }
    let body = request(context, &["api", "feedback", "entries"], &query).await?;
    if args.has("--json") {
        return json_output(&body);
    }
    let Some(entries) = body["entries"]
        .as_array()
        .filter(|entries| !entries.is_empty())
    else {
        return Ok(stdout("No feedback entries.\n".to_owned()));
    };
    let mut output = String::new();
    for entry in entries {
        let state = if entry["reviewed"].as_bool() == Some(true) {
            "reviewed"
        } else {
            "unreviewed"
        };
        let evidence = entry["evidence"]
            .as_str()
            .unwrap_or_default()
            .split([
                '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
                '\u{2029}',
            ])
            .next()
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect::<String>();
        let disposition = entry["disposition"]
            .as_str()
            .filter(|text| !text.is_empty())
            .unwrap_or("-");
        let _ = writeln!(
            output,
            "{}  {}  {}/{}  {}  {state}  {}",
            display(&entry["id"]),
            display(&entry["created_at"]),
            display(&entry["kind"]),
            display(&entry["frequency"]),
            escape_terminal_text(disposition),
            escape_terminal_text(&evidence)
        );
    }
    Ok(stdout(output))
}

async fn page(
    context: &OperatorContext,
    click: &Click<'_>,
    args: &Arguments<'_>,
    section: &str,
) -> Result<OperatorOutput, OperatorOutput> {
    let offset = integer(click, args, "--offset", 0, 0, None)?.to_string();
    let limit = integer(click, args, "--limit", 50, 1, Some(100))?.to_string();
    let body = request(
        context,
        &["api", "feedback", "review", args.positions[0], section],
        &[("offset", &offset), ("limit", &limit)],
    )
    .await?;
    json_output(&body)
}

async fn status(context: &OperatorContext, json: bool) -> Result<OperatorOutput, OperatorOutput> {
    let body = request(context, &["api", "feedback", "status"], &[]).await?;
    if json {
        return json_output(&body);
    }
    let backlog = body.get("backlog").map_or_else(|| "0".to_owned(), display);
    let mut output = format!("Backlog: {backlog} unreviewed\n");
    let run = &body["latest_run"];
    if run.is_object() {
        let _ = writeln!(
            output,
            "Latest run: {}  {}  rows={}  {}",
            display(&run["id"]),
            display(&run["status"]),
            display(&run["rows_considered"]),
            display(&run["created_at"])
        );
    } else {
        output.push_str("Latest run: none\n");
    }
    let schedule = &body["schedule"];
    if schedule.is_object() {
        let enabled = if schedule["enabled"].as_bool() == Some(true) {
            "enabled"
        } else {
            "disabled"
        };
        let _ = writeln!(
            output,
            "Schedule: {} ({})  {enabled}  next={}  last={}",
            display(&schedule["cron_expr"]),
            display(&schedule["timezone"]),
            display(&schedule["next_run_at"]),
            display(&schedule["last_status"])
        );
    } else {
        output.push_str("Schedule: not registered\n");
    }
    Ok(stdout(output))
}

fn integer(
    click: &Click<'_>,
    args: &Arguments<'_>,
    name: &str,
    default: i64,
    min: i64,
    max: Option<i64>,
) -> Result<i64, OperatorOutput> {
    let Some(raw) = args.value(name) else {
        return Ok(default);
    };
    let value = raw.trim().parse::<i64>().map_err(|_| {
        click.usage_error(&format!(
            "Invalid value for '{name}': {} is not a valid integer range.",
            python_repr(raw)
        ))
    })?;
    if value < min || max.is_some_and(|max| value > max) {
        let range = max.map_or_else(|| format!("x>={min}"), |max| format!("{min}<=x<={max}"));
        return Err(click.usage_error(&format!(
            "Invalid value for '{name}': {value} is not in the range {range}."
        )));
    }
    Ok(value)
}

fn display(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => escape_terminal_text(text).into_owned(),
        value => escape_terminal_text(&value.to_string()).into_owned(),
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}

fn json_output(body: &Value) -> Result<OperatorOutput, OperatorOutput> {
    OperatorOutput::json(body).map_err(|error| failure(&error.message))
}
