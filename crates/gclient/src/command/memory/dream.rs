//! Start, observe, or revert a daemon-owned memory dream run.

mod render;

use std::future::pending;
use std::io::{self, Write};
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};
use tokio::time::{sleep, Instant};

use super::super::click::{Click, ValueOption};
use super::super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};

const GROUP: Click<'static> = Click {
    command: "memory dream",
    usage: "Usage: gobby memory dream [OPTIONS] [COMMAND] [ARGS]...\n",
};
const GROUP_HELP: &str = concat!(
    "\n  Start a memory dream sweep and watch it to a terminal status.\n\n",
    "  The daemon runs the sweep asynchronously: the CLI prints the run ID\n",
    "  immediately, polls the run every two seconds, and renders progress whenever\n",
    "  the durable checkpoint changes. --timeout bounds only the client-side wait;\n",
    "  stopping the wait (deadline or Ctrl-C) leaves the daemon run active and\n",
    "  prints the status command to resume observation.\n\n",
    "Options:\n",
    "  --dry-run                       Build the dream plan without mutating\n",
    "                                  memories\n",
    "  --skip-consolidation            Skip consolidation planning and leave\n",
    "                                  candidates for review\n",
    "  --memory-type [fact|preference|pattern|context]\n",
    "                                  Limit the scan to a memory type\n",
    "  --full / --no-full              Ignore the redream cooldown and sweep every\n",
    "                                  active in-scope memory once  [default: no-\n",
    "                                  full]\n",
    "  --timeout FLOAT RANGE           Client-side polling deadline in seconds; 0\n",
    "                                  waits until the run is terminal  [default:\n",
    "                                  0.0; x>=0.0]\n",
    "  --help                          Show this message and exit.\n\n",
    "Commands:\n",
    "  revert  Revert a completed memory dream run.\n",
    "  status  Show a memory dream run.\n",
);
const VALUES: &[ValueOption] = &[
    ValueOption {
        long: "--memory-type",
        short: None,
    },
    ValueOption {
        long: "--timeout",
        short: None,
    },
];
const SWITCHES: &[&str] = &["--dry-run", "--skip-consolidation", "--full", "--no-full"];
const DEADLINE: Duration = Duration::from_secs(30);
const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(super) async fn run(arguments: &[String], client: &OperatorClient) -> OperatorOutput {
    execute(arguments, client)
        .await
        .unwrap_or_else(|error| error)
}

async fn execute(
    arguments: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let (group, subcommand) = split_group(arguments);
    let args = GROUP.parse(group, SWITCHES, VALUES)?;
    if args.has("--help") {
        return Ok(GROUP.help(GROUP_HELP));
    }
    let timeout = args
        .value("--timeout")
        .map(parse_timeout)
        .transpose()?
        .unwrap_or_default();
    let memory_type = args.value("--memory-type");
    if let Some(kind) = memory_type {
        if !matches!(kind, "fact" | "preference" | "pattern" | "context") {
            return Err(GROUP.usage_error(&format!(
                "Invalid value for '--memory-type': '{}' is not one of 'fact', 'preference', 'pattern', 'context'.",
                escape_terminal_text(kind)
            )));
        }
    }
    if let Some((command, tail)) = subcommand.split_first() {
        return run_subcommand(command, tail, client).await;
    }
    let full_sweep = group
        .iter()
        .rev()
        .find_map(|arg| match arg.as_str() {
            "--full" => Some(true),
            "--no-full" => Some(false),
            _ => None,
        })
        .unwrap_or_default();
    start(
        client,
        &json!({
            "dry_run": args.has("--dry-run"),
            "skip_consolidation": args.has("--skip-consolidation"),
            "memory_type": memory_type,
            "full_sweep": full_sweep,
        }),
        timeout,
    )
    .await
}

fn split_group(arguments: &[String]) -> (&[String], &[String]) {
    let mut words = arguments.iter().enumerate();
    while let Some((index, word)) = words.next() {
        match word.as_str() {
            "--" => return (&arguments[..index], &arguments[index + 1..]),
            "--memory-type" | "--timeout" => {
                words.next();
            }
            option if option.starts_with('-') && option != "-" => {}
            _ => return arguments.split_at(index),
        }
    }
    (arguments, &[])
}

fn parse_timeout(value: &str) -> Result<Duration, OperatorOutput> {
    let seconds: f64 = value.parse().map_err(|_| {
        GROUP.usage_error(&format!(
            "Invalid value for '--timeout': '{}' is not a valid float.",
            escape_terminal_text(value)
        ))
    })?;
    Duration::try_from_secs_f64(seconds)
        .ok()
        .filter(|duration| Instant::now().checked_add(*duration).is_some())
        .ok_or_else(|| {
            GROUP.usage_error(&format!(
                "Invalid value for '--timeout': {} is not in the range x>=0.0.",
                escape_terminal_text(value)
            ))
        })
}

async fn run_subcommand(
    command: &str,
    tail: &[String],
    client: &OperatorClient,
) -> Result<OperatorOutput, OperatorOutput> {
    let (click, description) = match command {
        "status" => (
            Click {
                command: "memory dream status",
                usage: "Usage: gobby memory dream status [OPTIONS] RUN_ID\n",
            },
            "Show a memory dream run.",
        ),
        "revert" => (
            Click {
                command: "memory dream revert",
                usage: "Usage: gobby memory dream revert [OPTIONS] RUN_ID\n",
            },
            "Revert a completed memory dream run.",
        ),
        _ => return Err(GROUP.unknown_command(command)),
    };
    let args = click.parse(tail, &[], &[])?;
    if args.has("--help") {
        return Ok(click.help(&format!(
            "\n  {description}\n\nOptions:\n  --help  Show this message and exit.\n"
        )));
    }
    click.exact_positions(&args.positions, &["RUN_ID"])?;
    let id = args.positions[0];
    if command == "status" {
        let data = request(
            client,
            Method::GET,
            &["memory", "dream", id],
            None,
            DEADLINE,
        )
        .await?;
        require_success(&data, "memory dream status failed")?;
        return Ok(render::status(&data["run"], id));
    }
    let data = request(
        client,
        Method::POST,
        &["memory", "dream", id, "revert"],
        None,
        Duration::from_secs(300),
    )
    .await?;
    require_success(&data, "memory dream revert failed")?;
    Ok(render::revert(&data, id))
}

async fn start(
    client: &OperatorClient,
    options: &Value,
    timeout: Duration,
) -> Result<OperatorOutput, OperatorOutput> {
    let data = request(
        client,
        Method::POST,
        &["memory", "dream"],
        Some(options),
        DEADLINE,
    )
    .await?;
    require_success(&data, "memory dream failed")?;
    let id = data["run_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| failure("daemon did not return a dream run ID"))?;
    let displayed_id = escape_terminal_text(id);
    if data["coalesced"] == true {
        progress(&format!(
            "Coalesced onto active dream run: {displayed_id}\n"
        ));
        if data["active"]["checkpoint"].is_object() {
            progress(&render::checkpoint(&data["active"]["checkpoint"]));
        }
    } else {
        progress(&format!("Started dream run: {displayed_id}\n"));
    }
    tokio::select! {
        result = watch(client, id, timeout) => result,
        () = interrupted() => Ok(OperatorOutput {
            exit: 1,
            stdout: format!("\nStopped watching; dream run {displayed_id} keeps running in the daemon.\n{}", resume_hint(&displayed_id)),
            stderr: "Aborted!\n".to_owned(),
        }),
    }
}

async fn interrupted() {
    if tokio::signal::ctrl_c().await.is_err() {
        pending::<()>().await;
    }
}

async fn watch(
    client: &OperatorClient,
    id: &str,
    timeout: Duration,
) -> Result<OperatorOutput, OperatorOutput> {
    let started = Instant::now();
    let mut last = Value::Null;
    loop {
        let data = request(
            client,
            Method::GET,
            &["memory", "dream", id],
            None,
            DEADLINE,
        )
        .await?;
        let run = &data["run"];
        let checkpoint = &run["checkpoint"];
        if checkpoint.is_object() && *checkpoint != last {
            progress(&render::checkpoint(checkpoint));
            last = checkpoint.clone();
        }
        if matches!(
            run["status"].as_str(),
            Some(
                "completed"
                    | "failed"
                    | "reverted"
                    | "revert_failed"
                    | "revert_forfeited"
                    | "interrupted"
                    | "partial"
            )
        ) {
            return Ok(render::terminal(run));
        }
        if !timeout.is_zero() && started.elapsed() >= timeout {
            let id = escape_terminal_text(id);
            return Ok(OperatorOutput {
                stdout: format!(
                    "Dream run {id} is still running; the daemon keeps working.\n{}",
                    resume_hint(&id)
                ),
                ..OperatorOutput::default()
            });
        }
        sleep(POLL_INTERVAL).await;
    }
}

fn resume_hint(id: &str) -> String {
    format!("Resume observation with: gobby memory dream status {id}\n")
}

fn progress(text: &str) {
    let mut output = io::stdout().lock();
    let _ = output.write_all(text.as_bytes());
    let _ = output.flush();
}

async fn request(
    client: &OperatorClient,
    method: Method,
    path: &[&str],
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, OperatorOutput> {
    let reply = client
        .request_with_deadline(method, path, &[], None, body, timeout)
        .await
        .map_err(|error| failure(&format!("Could not reach daemon: {}", error.message)))?;
    if reply.status.is_server_error() {
        return Err(failure(&status_error(reply.status)));
    }
    if reply.status.is_client_error() {
        let detail = reply.body.as_ref().and_then(|body| {
            ["error", "detail", "message"].iter().find_map(|name| {
                body.get(*name)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            })
        });
        return Err(match detail {
            Some(detail) => failure(detail),
            None => failure(&format!("Daemon returned HTTP {}", reply.status.as_u16())),
        });
    }
    let body = reply
        .body
        .ok_or_else(|| failure("Daemon returned invalid JSON"))?;
    if !body.is_object() {
        return Err(failure("Daemon returned an unexpected response"));
    }
    Ok(body)
}

fn require_success(value: &Value, fallback: &str) -> Result<(), OperatorOutput> {
    if value["success"] == true {
        Ok(())
    } else {
        Err(failure(value["error"].as_str().unwrap_or(fallback)))
    }
}

fn failure(message: &str) -> OperatorOutput {
    OperatorOutput {
        exit: 1,
        stderr: format!("Error: {}\n", escape_terminal_text(message)),
        ..OperatorOutput::default()
    }
}
