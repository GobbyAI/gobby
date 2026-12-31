//! Dormant operator commands for the plan registry.

use std::borrow::Cow;
use std::fmt::Write;
use std::path::Path;

use reqwest::Method;
use serde_json::{json, Value};

use super::click::{Arguments, Click, ValueOption};
use super::operator::{escape_terminal_text, status_error, OperatorClient, OperatorOutput};
use super::rollback::python_repr;
use super::CommandError;

const GROUP: Click<'static> = Click {
    command: "plans",
    usage: "Usage: gobby plans [OPTIONS] COMMAND [ARGS]...\n",
};
const LIST: Click<'static> = Click {
    command: "plans list",
    usage: "Usage: gobby plans list [OPTIONS]\n",
};
const SHOW: Click<'static> = Click {
    command: "plans show",
    usage: "Usage: gobby plans show [OPTIONS] PLAN_ID\n",
};
const ARCHIVE: Click<'static> = Click {
    command: "plans archive",
    usage: "Usage: gobby plans archive [OPTIONS] PLAN_ID\n",
};
const REVIEW_RUNS: Click<'static> = Click {
    command: "plans review-runs",
    usage: "Usage: gobby plans review-runs [OPTIONS] PLANNING_TASK_REF\n",
};
const REGISTER: Click<'static> = Click {
    command: "plans register",
    usage: "Usage: gobby plans register [OPTIONS] PLAN_PATH\n",
};
const VALIDATE: Click<'static> = Click {
    command: "plans validate",
    usage: "Usage: gobby plans validate [OPTIONS] PLAN_FILE\n",
};
const REVIEW_EVIDENCE: Click<'static> = Click {
    command: "plans review-evidence",
    usage: "Usage: gobby plans review-evidence [OPTIONS]\n",
};

const GROUP_HELP: &str = "
  Manage DB-backed plan records.

Options:
  --help  Show this message and exit.

Commands:
  archive          Archive a plan and remove its managed coverage manifest.
  list             List plans.
  register         Register a plan and emit its managed coverage manifest.
  review-evidence  List recent plan-review evidence.
  review-runs      Show the plan expansion review-runs handoff surface.
  show             Show one plan.
  validate         Validate a plan file.
";
const LIST_HELP: &str = "
  List plans.

Options:
  --state [active|archived]
  --kind [implementation|strategy]
  --project TEXT
  --help                          Show this message and exit.
";
const SHOW_HELP: &str = "
  Show one plan.

Options:
  --project TEXT
  --help          Show this message and exit.
";
const ARCHIVE_HELP: &str = "
  Archive a plan and remove its managed coverage manifest.

Options:
  --reason TEXT
  --project TEXT
  --help          Show this message and exit.
";
const REVIEW_RUNS_HELP: &str = "
  Show the plan expansion review-runs handoff surface.

Options:
  --help  Show this message and exit.
";
const REGISTER_HELP: &str = "
  Register a plan and emit its managed coverage manifest.

Options:
  --plan-id TEXT
  --kind TEXT           [default: implementation]
  --root-task-ref TEXT
  --project TEXT
  --help                Show this message and exit.
";
const VALIDATE_HELP: &str = "
  Validate a plan file.

Options:
  -p, --project TEXT           Project name, UUID, or checkout path. Relative
                               plan paths use the selected checkout.
  --mode [standard|expansion]  Validation mode.  [default: standard]
  --help                       Show this message and exit.
";
const REVIEW_EVIDENCE_HELP: &str = "
  List recent plan-review evidence.

Options:
  --plan FILE
  --open                 Show only live evidence.
  --json                 Emit a stable JSON envelope.
  --limit INTEGER RANGE  [default: 50; 1<=x<=500]
  --help                 Show this message and exit.
";

const PROJECT: ValueOption = ValueOption {
    long: "--project",
    short: None,
};
const LIST_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--state",
        short: None,
    },
    ValueOption {
        long: "--kind",
        short: None,
    },
    PROJECT,
];
const SHOW_OPTIONS: &[ValueOption] = &[PROJECT];
const ARCHIVE_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--reason",
        short: None,
    },
    PROJECT,
];
const REGISTER_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--plan-id",
        short: None,
    },
    ValueOption {
        long: "--kind",
        short: None,
    },
    ValueOption {
        long: "--root-task-ref",
        short: None,
    },
    PROJECT,
];
const VALIDATE_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--project",
        short: Some("-p"),
    },
    ValueOption {
        long: "--mode",
        short: None,
    },
];
const REVIEW_EVIDENCE_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--plan",
        short: None,
    },
    ValueOption {
        long: "--limit",
        short: None,
    },
];
const STATES: [&str; 2] = ["active", "archived"];
const KINDS: [&str; 2] = ["implementation", "strategy"];

enum RegistryCommand {
    List,
    Show,
    Archive,
}

pub(super) async fn run(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let (verb, rest) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let (command, parsed) = match verb {
        "list" => (
            RegistryCommand::List,
            parse(&LIST, rest, LIST_HELP, LIST_OPTIONS, &[]),
        ),
        "show" => (
            RegistryCommand::Show,
            parse(&SHOW, rest, SHOW_HELP, SHOW_OPTIONS, &["PLAN_ID"]),
        ),
        "archive" => (
            RegistryCommand::Archive,
            parse(&ARCHIVE, rest, ARCHIVE_HELP, ARCHIVE_OPTIONS, &["PLAN_ID"]),
        ),
        "review-runs" => {
            return match parse(
                &REVIEW_RUNS,
                rest,
                REVIEW_RUNS_HELP,
                &[],
                &["PLANNING_TASK_REF"],
            ) {
                Ok(parsed) => stdout(format!(
                    "Run expansion QA coverage via gobby-tasks-ops:run_expansion_qa_coverage for planning task {}.\n",
                    escape_terminal_text(parsed.positions[0]),
                )),
                Err(output) => output,
            };
        }
        "register" => return register(rest, cwd, client).await,
        "validate" => return validate(rest, cwd, client).await,
        "review-evidence" => return review_evidence(rest, cwd, client).await,
        _ => return GROUP.unknown_command(verb),
    };
    let parsed = match parsed {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    let mut request = match command {
        RegistryCommand::List => {
            let mut request = json!({});
            for (option, key, choices) in
                [("--state", "state", STATES), ("--kind", "plan_kind", KINDS)]
            {
                if let Some(value) = parsed.value(option) {
                    if !choices.contains(&value) {
                        return LIST.usage_error(&format!(
                            "Invalid value for '{option}': {} is not one of '{}', '{}'.",
                            python_repr(value),
                            choices[0],
                            choices[1],
                        ));
                    }
                    request[key] = json!(value);
                }
            }
            request
        }
        RegistryCommand::Show => json!({"plan_id_or_ref": parsed.positions[0]}),
        RegistryCommand::Archive => {
            let mut request = json!({"plan_id": parsed.positions[0]});
            if let Some(reason) = parsed.value("--reason") {
                request["reason"] = json!(reason);
            }
            request
        }
    };
    if let Some(project) = parsed.value("--project").filter(|value| !value.is_empty()) {
        request["project"] = json!(project);
    } else {
        match client.resolve_project(cwd, None).await {
            Ok(Some(project)) => request["project"] = json!(project),
            Ok(None) => {}
            Err(error) => return OperatorOutput::from_error(error),
        }
    }
    command
        .registry(client, &request)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

async fn register(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let parsed = match parse(
        &REGISTER,
        arguments,
        REGISTER_HELP,
        REGISTER_OPTIONS,
        &["PLAN_PATH"],
    ) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    let path = parsed.positions[0];
    let local_path = cwd.join(path);
    let invalid = match local_path.metadata() {
        Ok(metadata) if metadata.is_dir() => Some("is a directory".into()),
        Ok(_) => None,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some("does not exist".into()),
        Err(error) => Some(format!(
            "could not be read: {}",
            escape_terminal_text(&error.to_string())
        )),
    };
    if let Some(reason) = invalid {
        return REGISTER.usage_error(&format!(
            "Invalid value for 'PLAN_PATH': File {} {reason}.",
            python_repr(path)
        ));
    }
    let plan_id = parsed
        .value("--plan-id")
        .filter(|id| !id.is_empty())
        .or_else(|| Path::new(path).file_stem().and_then(|stem| stem.to_str()))
        .unwrap_or(path);
    let mut request = json!({
        "plan_path": path,
        "plan_id": plan_id,
        "plan_kind": parsed.value("--kind").unwrap_or("implementation"),
    });
    if let Some(root) = parsed
        .value("--root-task-ref")
        .filter(|root| !root.is_empty())
    {
        request["root_task_ref"] = json!(root);
    }
    match client.resolve_project(cwd, parsed.value("--project")).await {
        Ok(Some(project)) => request["project"] = json!(project),
        Ok(None) => {}
        Err(error) => return OperatorOutput::from_error(error),
    }
    let result = async {
        let result = registry_request(
            client,
            "create_plan",
            None,
            &request,
            true,
            "plan registration failed",
        )
        .await?;
        let plan = &result["plan"];
        Ok(stdout(format!(
            "Registered {} ({})\n",
            field(plan, "plan_id")?,
            field(plan, "state")?
        )))
    }
    .await;
    result.unwrap_or_else(OperatorOutput::from_error)
}

async fn validate(arguments: &[String], cwd: &Path, client: &OperatorClient) -> OperatorOutput {
    let parsed = match parse(
        &VALIDATE,
        arguments,
        VALIDATE_HELP,
        VALIDATE_OPTIONS,
        &["PLAN_FILE"],
    ) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    let mode = parsed.value("--mode").unwrap_or("standard");
    if !["standard", "expansion"].contains(&mode) {
        return VALIDATE.usage_error(&format!(
            "Invalid value for '--mode': {} is not one of 'standard', 'expansion'.",
            python_repr(mode),
        ));
    }
    let file = parsed.positions[0];
    let mut request = json!({"mode": mode});
    let project = if let Some(selector) = parsed.value("--project") {
        let directory = cwd.join(selector);
        request["project"] = if directory.is_dir() {
            json!(directory)
        } else {
            json!(selector)
        };
        request["plan_file"] = json!(file);
        None
    } else {
        request["plan_file"] = json!(cwd.join(file));
        match client.resolve_project(cwd, None).await {
            Ok(project) => project,
            Err(error) => return OperatorOutput::from_error(error),
        }
    };
    match registry_request(
        client,
        "validate_plan",
        project.as_deref(),
        &request,
        false,
        "plan validation failed",
    )
    .await
    {
        Ok(result) => render_validation(&result),
        Err(error) => OperatorOutput::from_error(error),
    }
}

async fn review_evidence(
    arguments: &[String],
    cwd: &Path,
    client: &OperatorClient,
) -> OperatorOutput {
    let parsed =
        match REVIEW_EVIDENCE.parse(arguments, &["--open", "--json"], REVIEW_EVIDENCE_OPTIONS) {
            Ok(parsed) => parsed,
            Err(output) => return output,
        };
    if parsed.has("--help") {
        return REVIEW_EVIDENCE.help(REVIEW_EVIDENCE_HELP);
    }
    if let Err(output) = REVIEW_EVIDENCE.exact_positions(&parsed.positions, &[]) {
        return output;
    }
    let limit = if let Some(raw) = parsed.value("--limit") {
        match raw.trim().parse::<i64>() {
            Ok(limit) if (1..=500).contains(&limit) => limit,
            Ok(limit) => {
                return REVIEW_EVIDENCE.usage_error(&format!(
                    "Invalid value for '--limit': {limit} is not in the range 1<=x<=500."
                ))
            }
            Err(_) => {
                return REVIEW_EVIDENCE.usage_error(&format!(
                    "Invalid value for '--limit': {} is not a valid integer.",
                    python_repr(raw)
                ))
            }
        }
    } else {
        50
    };
    let mut request = json!({"limit": limit, "live": parsed.has("--open")});
    if let Some(path) = parsed.value("--plan") {
        request["plan_path"] = json!(path);
    }
    let result = async {
        let project = client.resolve_project(cwd, None).await?;
        let result = registry_request(
            client,
            "list_plan_review_evidence",
            project.as_deref(),
            &request,
            false,
            "plan review evidence request failed",
        )
        .await?;
        render_evidence(&result, parsed.has("--json"))
    }
    .await;
    result.unwrap_or_else(OperatorOutput::from_error)
}

fn parse<'a>(
    command: &Click<'_>,
    arguments: &'a [String],
    help: &str,
    options: &[ValueOption],
    positions: &[&str],
) -> Result<Arguments<'a>, OperatorOutput> {
    let parsed = command.parse(arguments, &[], options)?;
    if parsed.has("--help") {
        return Err(command.help(help));
    }
    command.exact_positions(&parsed.positions, positions)?;
    Ok(parsed)
}

impl RegistryCommand {
    async fn registry(
        self,
        client: &OperatorClient,
        request: &Value,
    ) -> Result<OperatorOutput, CommandError> {
        let (tool, fallback) = match self {
            Self::List => ("list_plans", "plan registry read failed"),
            Self::Show => ("get_plan", "plan registry read failed"),
            Self::Archive => ("archive_plan", "plan registry request failed"),
        };
        let result = registry_request(client, tool, None, request, true, fallback).await?;
        match self {
            Self::List => render_list(&result["plans"]),
            Self::Show => render_plan(&result["plan"]),
            Self::Archive => {
                let plan = &result["plan"];
                Ok(stdout(format!(
                    "Archived {}: {}\n",
                    field(plan, "plan_id")?,
                    field(plan, "plan_path")?,
                )))
            }
        }
    }
}

async fn registry_request(
    client: &OperatorClient,
    tool: &str,
    project: Option<&str>,
    request: &Value,
    require_ok: bool,
    fallback: &str,
) -> Result<Value, CommandError> {
    let reply = client
        .request(
            Method::POST,
            &["api", "mcp", "gobby-plans", "tools", tool],
            &[],
            project,
            Some(request),
        )
        .await?;
    if reply.status.is_server_error() {
        return Err(CommandError {
            code: 1,
            message: status_error(reply.status),
        });
    }
    let mut body = reply.into_json()?;
    let result = body.get("result").unwrap_or(&body);
    if body["success"] != true || result["ok"] == false || (require_ok && result["ok"] != true) {
        let message = if tool == "create_plan" && result["error"] == "missing_root_task_ref" {
            "--root-task-ref is required when it cannot be inferred"
        } else {
            result["message"]
                .as_str()
                .or_else(|| body["message"].as_str())
                .or_else(|| body["error"].as_str())
                .unwrap_or(fallback)
        };
        return Err(CommandError {
            code: 1,
            message: format!("Error: {}", escape_terminal_text(message)),
        });
    }
    Ok(body.get_mut("result").map(Value::take).unwrap_or(body))
}

fn render_validation(result: &Value) -> OperatorOutput {
    let valid = result["valid"] == true;
    let mut output = OperatorOutput::default();
    let errors = result["errors"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    if !valid {
        for message in errors {
            let _ = writeln!(output.stderr, "Error: {}", escape_terminal_text(message));
        }
    }
    let warnings = result["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let symbol_warnings = result["symbol_validation"]["issues"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|issue| issue["blocking"] == false)
        .filter_map(|issue| issue["message"].as_str());
    let mut seen = std::collections::HashSet::new();
    for message in warnings.chain(symbol_warnings) {
        if seen.insert(message) {
            let _ = writeln!(output.stderr, "Warning: {}", escape_terminal_text(message));
        }
    }
    if !valid {
        output.exit = 1;
        output.stderr.push_str("Error: Plan validation failed\n");
        return output;
    }
    let path = match field(result, "path") {
        Ok(path) => path,
        Err(error) => return OperatorOutput::from_error(error),
    };
    let phases = result["phases"].as_object();
    let count = result["phase_count"]
        .as_u64()
        .unwrap_or_else(|| phases.map_or(0, |phases| phases.len() as u64));
    let _ = writeln!(output.stdout, "Plan: {path}\nPhases: {count}");
    if let Some(phases) = phases {
        let mut phases: Vec<_> = phases.iter().collect();
        phases.sort_by_key(|(number, _)| number.parse::<u64>().unwrap_or(u64::MAX));
        for (number, title) in phases {
            let number = escape_terminal_text(number);
            let title = escape_terminal_text(title.as_str().unwrap_or_default());
            let _ = writeln!(output.stdout, "  {number}: {title}");
        }
    } else {
        output.stdout.push_str("  No phase metadata available\n");
    }
    output
}

fn render_evidence(result: &Value, as_json: bool) -> Result<OperatorOutput, CommandError> {
    let evidence = result["evidence"].as_array().ok_or_else(|| CommandError {
        code: 1,
        message: "Error: invalid plan review evidence response".into(),
    })?;
    if as_json {
        let encoded =
            serde_json::to_string_pretty(&json!({"evidence": evidence})).map_err(|error| {
                CommandError {
                    code: 1,
                    message: error.to_string(),
                }
            })?;
        return Ok(stdout(format!("{encoded}\n")));
    }
    if evidence.is_empty() {
        return Ok(stdout("No plan review evidence found.\n".into()));
    }
    const LABELS: [&str; 9] = [
        "Evidence", "Plan", "Round", "Binding", "State", "Lease", "Manifest", "Lesson", "Created",
    ];
    let rows = evidence
        .iter()
        .map(|row| {
            let short = |key: &str, count| {
                row[key]
                    .as_str()
                    .unwrap_or("-")
                    .chars()
                    .take(count)
                    .collect::<String>()
            };
            Ok([
                escape_terminal_text(&short("evidence_id", 8)).into_owned(),
                field(row, "plan_path")?.into_owned(),
                row["round"]
                    .as_i64()
                    .ok_or_else(|| {
                        CommandError::connection("invalid round in plan review evidence response")
                    })?
                    .to_string(),
                field(row, "binding_kind")?.into_owned(),
                field(row, "state")?.into_owned(),
                escape_terminal_text(&short("lease_expires_at", 19)).into_owned(),
                escape_terminal_text(row["manifest_state"].as_str().unwrap_or("-")).into_owned(),
                escape_terminal_text(row["lesson_mint_status"].as_str().unwrap_or("-"))
                    .into_owned(),
                escape_terminal_text(&short("created_at", 19)).into_owned(),
            ])
        })
        .collect::<Result<Vec<_>, CommandError>>()?;
    let mut widths = LABELS.map(str::len);
    for row in &rows {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = (*width).max(value.chars().count());
        }
    }
    let format_row = |row: [&str; 9]| {
        row.into_iter()
            .zip(widths)
            .map(|(value, width)| format!("{value:<width$}"))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let rule = widths.map(|width| "-".repeat(width));
    let mut table = format!("{}\n{}\n", format_row(LABELS), rule.join("  "));
    for row in &rows {
        let _ = writeln!(table, "{}", format_row(row.each_ref().map(String::as_str)));
    }
    Ok(stdout(table))
}

fn render_list(plans: &Value) -> Result<OperatorOutput, CommandError> {
    let rows = plans
        .as_array()
        .ok_or_else(|| CommandError::connection("invalid plan registry listing"))?;
    let mut output = String::new();
    for row in rows {
        let _ = writeln!(
            output,
            "{}\t{}\t{}\t{}\t{}",
            field(row, "plan_id")?,
            field(row, "state")?,
            field(row, "plan_kind")?,
            field(row, "root_task_ref")?,
            field(row, "plan_path")?,
        );
    }
    Ok(stdout(output))
}

fn render_plan(plan: &Value) -> Result<OperatorOutput, CommandError> {
    let mut output = String::new();
    for key in [
        "id",
        "project_id",
        "plan_id",
        "plan_path",
        "plan_hash",
        "plan_kind",
        "state",
        "root_task_ref",
        "created_at",
        "updated_at",
        "archived_at",
    ] {
        let _ = writeln!(output, "{key}: {}", field(plan, key)?);
    }
    Ok(stdout(output))
}

fn field<'a>(row: &'a Value, key: &str) -> Result<Cow<'a, str>, CommandError> {
    match row.get(key) {
        Some(Value::Null) => Ok(Cow::Borrowed("None")),
        Some(Value::String(value)) => Ok(escape_terminal_text(value)),
        _ => Err(CommandError::connection(
            "invalid field in plan registry response",
        )),
    }
}

fn stdout(stdout: String) -> OperatorOutput {
    OperatorOutput {
        stdout,
        ..OperatorOutput::default()
    }
}
