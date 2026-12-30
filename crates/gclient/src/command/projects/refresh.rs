use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use super::{
    escape_terminal_text, projects, reply_json, resolve, text, Click, CommandError, OperatorClient,
    OperatorOutput,
};
use crate::command::click::{Arguments, ValueOption};
use crate::command::operator::escape_terminal_multiline;

const CLICK: Click<'_> = Click {
    command: "projects refresh-verification",
    usage: "Usage: gobby projects refresh-verification [OPTIONS] [PROJECT_REF]\n",
};
const HELP: &str = "
  Refresh .gobby/project.json verification commands.

Options:
  --fix                           Write refreshed verification commands
  --ai [auto|on|off]               AI synthesis mode  [default: auto]
  --profile [feature_low|feature_mid|feature_high]
                                  Override synthesis feature profile
  --candidate TEXT                Provider/model candidate for AI synthesis;
                                  repeatable
  --json                          Output as JSON
  --help                          Show this message and exit.
";
const AI_MODES: &[&str] = &["auto", "on", "off"];
const PROFILES: &[&str] = &["feature_low", "feature_mid", "feature_high"];
const DEADLINE: Duration = Duration::from_secs(120);

#[derive(Deserialize)]
struct Report {
    project_json: String,
    changed: bool,
    written: bool,
    warnings: Vec<String>,
    diff: Option<String>,
    ai: AiReport,
}

#[derive(Deserialize)]
struct AiReport {
    error: Option<String>,
    rejected: Vec<Value>,
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let args = match parse(arguments) {
        Ok(args) => args,
        Err(output) => return output,
    };
    refresh(&args, cwd, client)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

fn parse(arguments: &[String]) -> Result<Arguments<'_>, OperatorOutput> {
    const VALUES: &[ValueOption] = &[
        ValueOption {
            long: "--ai",
            short: None,
        },
        ValueOption {
            long: "--profile",
            short: None,
        },
        ValueOption {
            long: "--candidate",
            short: None,
        },
    ];
    let args = CLICK.parse(arguments, &["--fix", "--json"], VALUES)?;
    if args.has("--help") {
        return Err(CLICK.help(HELP));
    }
    if args.positions.len() > 1 {
        return Err(CLICK.extra_arguments(&args.positions[1..]));
    }
    for (option, choices) in [("--ai", AI_MODES), ("--profile", PROFILES)] {
        if let Some(value) = args.value(option) {
            if !choices.contains(&value) {
                return Err(CLICK.usage_error(&format!(
                    "Invalid value for '{option}': '{value}' is not one of '{}'.",
                    choices.join("', '")
                )));
            }
        }
    }
    Ok(args)
}

async fn refresh(
    args: &Arguments<'_>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<OperatorOutput, CommandError> {
    let project = project_id(args.positions.first().copied(), cwd, client).await?;
    let mode = args.value("--ai").unwrap_or("auto");
    let fix = args.has("--fix");
    let mut payload = json!({"fix": fix, "ai": mode});
    if let Some(profile) = args.value("--profile") {
        payload["profile"] = json!(profile);
    }
    let candidates: Vec<_> = args.values("--candidate").collect();
    if !candidates.is_empty() {
        payload["candidates"] = json!(candidates);
    }
    let reply = client
        .request_with_deadline(
            Method::POST,
            &["api", "projects", &project, "verification", "refresh"],
            &[],
            None,
            Some(&payload),
            DEADLINE,
        )
        .await?;
    let json = args.has("--json");
    let refresh_error = reply
        .body
        .as_ref()
        .filter(|_| reply.status == StatusCode::UNPROCESSABLE_ENTITY)
        .and_then(|body| body.get("error"))
        .and_then(Value::as_str);
    if let Some(error) = refresh_error {
        if json {
            let mut output = OperatorOutput::json(&json!({"error": error}))?;
            output.exit = 1;
            return Ok(output);
        }
        return Err(CommandError {
            code: 1,
            message: escape_terminal_text(error).into_owned(),
        });
    }
    let body = reply_json(reply)?;
    if json {
        return OperatorOutput::json(&body);
    }
    let report = serde_json::from_value(body)
        .map_err(|_| CommandError::connection("invalid verification refresh reply"))?;
    Ok(render(report, mode, fix))
}

async fn project_id(
    reference: Option<&str>,
    cwd: &Path,
    client: &OperatorClient,
) -> Result<String, CommandError> {
    if let Some(reference) = reference {
        if let Ok(id) = Uuid::parse_str(reference) {
            return Ok(id.to_string());
        }
        let rows = projects(client, &[]).await?;
        let row = resolve(&rows, reference)?;
        return Uuid::parse_str(text(row, "id")?)
            .map(|id| id.to_string())
            .map_err(|_| CommandError::connection("invalid project ID in daemon response"));
    }
    client.resolve_project(cwd, None).await?.ok_or_else(|| {
        let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
        let directory = cwd.to_string_lossy();
        let shown = escape_terminal_text(&directory);
        CommandError {
            code: 1,
            message: format!(
                "No .gobby/project.json found in {shown}.\nRun 'gobby init -C {shown}' to initialize this project."
            ),
        }
    })
}

fn render(report: Report, mode: &str, fix: bool) -> OperatorOutput {
    let mut output = OperatorOutput::default();
    for warning in report.warnings {
        let _ = writeln!(output.stderr, "Warning: {}", escape_terminal_text(&warning));
    }
    if report.changed {
        let path = escape_terminal_text(&report.project_json);
        if report.written {
            let _ = writeln!(output.stdout, "Updated verification commands in {path}.");
        } else {
            let _ = writeln!(output.stdout, "Previewing verification refresh for {path}.");
        }
        if let Some(diff) = report.diff.filter(|diff| !diff.is_empty()) {
            let _ = writeln!(output.stdout, "{}", escape_terminal_multiline(&diff));
        }
        if !fix {
            output.stdout.push_str("Run with --fix to write changes.\n");
        }
    } else {
        output
            .stdout
            .push_str("Verification commands already up to date.\n");
    }
    if let Some(error) = report.ai.error.filter(|_| mode == "auto") {
        let _ = writeln!(
            output.stderr,
            "AI synthesis unavailable; used deterministic refresh: {}",
            escape_terminal_text(&error)
        );
    }
    if !report.ai.rejected.is_empty() {
        let _ = writeln!(
            output.stderr,
            "Rejected {} AI command(s).",
            report.ai.rejected.len()
        );
    }
    output
}
