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
        "register" | "review-evidence" | "validate" => {
            return GROUP.usage_error(&format!("Command '{verb}' is not available in gclient."));
        }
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
        let reply = client
            .request(
                Method::POST,
                &["api", "mcp", "gobby-plans", "tools", tool],
                &[],
                None,
                Some(request),
            )
            .await?;
        if reply.status.is_server_error() {
            return Err(CommandError {
                code: 1,
                message: status_error(reply.status),
            });
        }
        let body = reply.into_json()?;
        let result = body.get("result").unwrap_or(&body);
        if body["success"] != true || result["ok"] != true {
            let message = result["message"]
                .as_str()
                .or_else(|| body["message"].as_str())
                .or_else(|| body["error"].as_str())
                .unwrap_or(fallback);
            return Err(CommandError {
                code: 1,
                message: format!("Error: {}", escape_terminal_text(message)),
            });
        }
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
