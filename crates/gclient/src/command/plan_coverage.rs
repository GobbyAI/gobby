use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use gobby_plans::coverage::{
    evaluate_coverage_matrix, evaluate_coverage_snapshot, parse_coverage_plan,
    write_coverage_manifest, CoverageScope, CoverageTask, ManifestError, MatrixError,
};
use reqwest::Method;
use serde_json::{json, Value};

use crate::command::click::{Arguments, Click, ValueOption};
use crate::command::operator::{escape_terminal_text, status_error, OperatorOutput};
use crate::command::rollback::python_repr;
use crate::command::CommandError;

use super::OperatorContext;

#[path = "plan_coverage_evidence.rs"]
mod evidence;

const PLAN: Click<'static> = Click {
    command: "plan",
    usage: "Usage: gobby plan [OPTIONS] COMMAND [ARGS]...\n",
};
const COVERAGE: Click<'static> = Click {
    command: "plan coverage",
    usage: "Usage: gobby plan coverage [OPTIONS]\n",
};
const PLAN_HELP: &str = "
  Plan commands.

Options:
  --help  Show this message and exit.

Commands:
  coverage  Evaluate plan coverage.
";
const COVERAGE_HELP: &str = "
  Evaluate plan coverage.

  Writes a coverage manifest and prints its path.

Options:
  --plan FILE                   [required]
  --plan-id TEXT                [required]
  --plan-hash TEXT              [required]
  --task-tree [db|matrix-file]  db reads live tasks; matrix-file reads
                                --matrix-file.  [required]
  --root-task TEXT              Root task ref (required for db mode).
  --project-id TEXT             Project UUID (required for db mode).
  --matrix-file FILE            Coverage matrix YAML/JSON (required for
                                matrix-file mode).
  --evidence TEXT
  --manifest FILE               Coverage manifest output path (defaults under
                                .gobby/plans/coverage).
  --regenerate
  --help                        Show this message and exit.
";
const REQUIRED: [&str; 4] = ["--plan", "--plan-id", "--plan-hash", "--task-tree"];
const OPTIONS: [ValueOption; 9] = [
    option("--plan"),
    option("--plan-id"),
    option("--plan-hash"),
    option("--task-tree"),
    option("--root-task"),
    option("--project-id"),
    option("--matrix-file"),
    option("--evidence"),
    option("--manifest"),
];

const fn option(long: &'static str) -> ValueOption {
    ValueOption { long, short: None }
}

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, rest) = match PLAN.subcommand(arguments, PLAN_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    if verb != "coverage" {
        return PLAN.unknown_command(verb);
    }
    let parsed = match COVERAGE.parse(rest, &["--regenerate"], &OPTIONS) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return COVERAGE.help(COVERAGE_HELP);
    }
    if let Err(output) = COVERAGE.exact_positions(&parsed.positions, &[]) {
        return output;
    }
    for required in REQUIRED {
        if parsed.value(required).is_none() {
            return COVERAGE.usage_error(&format!("Missing option '{required}'."));
        }
    }
    let source = parsed.value("--task-tree").unwrap_or_default();
    if !matches!(source, "db" | "matrix-file") {
        return COVERAGE.usage_error(&format!(
            "Invalid value for '--task-tree': {} is not one of 'db', 'matrix-file'.",
            python_repr(source)
        ));
    }
    for (key, must_exist) in [
        ("--plan", true),
        ("--matrix-file", true),
        ("--manifest", false),
    ] {
        if let Some(value) = parsed.value(key) {
            let path = context.cwd.join(value);
            let problem = if path.is_dir() {
                Some("is a directory")
            } else if must_exist && !path.exists() {
                Some("does not exist")
            } else {
                None
            };
            if let Some(problem) = problem {
                return COVERAGE.usage_error(&format!(
                    "Invalid value for '{key}': File {} {problem}.",
                    python_repr(value)
                ));
            }
        }
    }
    coverage(parsed, source, context)
        .await
        .unwrap_or_else(|mut error| {
            if !error.message.starts_with("Error: ") {
                error.message = format!("Error: {}", error.message);
            }
            OperatorOutput::from_error(error)
        })
}

async fn coverage(
    args: Arguments<'_>,
    source: &str,
    context: &OperatorContext,
) -> Result<OperatorOutput, CommandError> {
    let request = evidence::parse(args.value("--evidence"))?;
    let matrix = args.value("--matrix-file");
    let root = args.value("--root-task");
    let project = args.value("--project-id");
    let database = source == "db";
    let cwd = &context.cwd;
    let mut snapshot = None;
    let evidence_rows = if let Some(request) = request.filter(|request| {
        // A matrix invocation with forbidden project scope never reads task evidence.
        database || project.is_none() || !matches!(request.kind, "task-diff" | "worktree-diff")
    }) {
        let task_backed = matches!(request.kind, "task-diff" | "worktree-diff");
        let metadata =
            if let Some(project) = project.filter(|id| database && task_backed && !id.is_empty()) {
                let (tasks, metadata) = coverage_snapshot(context, project, Some(request)).await?;
                snapshot = Some(tasks);
                metadata
            } else {
                Value::Null
            };
        let cwd: PathBuf = cwd.to_owned();
        let has_db_scope = database && project.is_some_and(|id| !id.is_empty());
        let (kind, reference) = (request.kind, request.reference.to_owned());
        let rows = tokio::task::spawn_blocking(move || {
            evidence::resolve(
                evidence::Request {
                    kind,
                    reference: &reference,
                },
                &cwd,
                has_db_scope,
                &metadata,
            )
        })
        .await
        .map_err(|_| error(3, "coverage evidence worker stopped"))??;
        Some(rows)
    } else {
        None
    };
    if !database {
        if root.is_some() || project.is_some() {
            return Err(error(
                6,
                "matrix-file coverage does not accept root-task/project-id",
            ));
        }
        if matrix.is_none() {
            return Err(error(6, "matrix-file coverage requires --matrix-file"));
        }
    } else if root.is_none_or(str::is_empty) {
        return Err(error(6, "db coverage requires --root-task"));
    } else if project.is_none_or(str::is_empty) {
        return Err(error(6, "db coverage requires --project-id"));
    }

    let plan_path = cwd.join(args.value("--plan").unwrap_or_default());
    let plan_bytes = read(&plan_path)?;
    let plan = parse_coverage_plan(&plan_path, &plan_bytes).map_err(|problem| error(3, problem))?;
    let plan_id = args.value("--plan-id").unwrap_or_default();
    let plan_hash = args.value("--plan-hash").unwrap_or_default();
    if plan.source_hash != plan_hash {
        return Err(error(
            4,
            format!(
                "plan hash {} does not match parsed hash {}",
                python_repr(plan_hash),
                python_repr(&plan.source_hash)
            ),
        ));
    }
    let mut payload = if !database {
        let matrix = read(&cwd.join(matrix.unwrap_or_default()))?;
        evaluate_coverage_matrix(&plan, plan_id, plan_hash, &matrix).map_err(|problem| {
            let code = if matches!(problem, MatrixError::Decode(_)) {
                3
            } else {
                4
            };
            error(code, problem.to_string())
        })?
    } else {
        let project_id = project.unwrap_or_default();
        let tasks = match snapshot {
            Some(tasks) => tasks,
            None => coverage_snapshot(context, project_id, None).await?.0,
        };
        let scope = CoverageScope {
            plan_id,
            plan_hash: Some(plan_hash),
            root_task_ref: root.unwrap_or_default(),
            project_id,
        };
        evaluate_coverage_snapshot(&plan, &scope, &tasks)
    };
    if let Some(rows) = evidence_rows {
        payload["header"]["evidence_summary"] =
            json!(rows.iter().map(evidence::Row::summary).collect::<Vec<_>>());
        if payload["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty())
        {
            let mut seen = HashSet::new();
            let evidence: Vec<_> = rows.iter().filter(|row| seen.insert(*row)).collect();
            payload["header"]["evidence"] = json!(evidence);
        }
    }
    let exit = coverage_status(&payload);
    let output = write_coverage_manifest(
        cwd,
        args.value("--manifest").map(Path::new),
        payload,
        args.has("--regenerate"),
    )
    .map_err(|problem| {
        let code = match problem {
            ManifestError::HashCollision { .. } => 5,
            ManifestError::EmptyComponent(_) => 7,
            ManifestError::ForeignIdentity => 8,
            _ => 3,
        };
        error(code, problem.to_string())
    })?;
    Ok(OperatorOutput {
        exit,
        stdout: format!("{}\n", escape_terminal_text(&output.to_string_lossy())),
        ..OperatorOutput::default()
    })
}

async fn coverage_snapshot(
    context: &OperatorContext,
    project: &str,
    request: Option<evidence::Request<'_>>,
) -> Result<(Vec<CoverageTask>, Value), CommandError> {
    let mut body = json!({"project_id": project});
    if let Some(request) = request {
        body["evidence"] = json!({"kind": request.kind, "task_ref": request.reference});
    }
    let reply = context
        .client()?
        .request(
            Method::POST,
            &[
                "api",
                "mcp",
                "gobby-plans",
                "tools",
                "get_coverage_snapshot",
            ],
            &[],
            None,
            Some(&body),
        )
        .await?;
    if reply.status.is_server_error() {
        return Err(error(1, status_error(reply.status)));
    }
    let mut answer = reply.into_json()?;
    if let Some(code) = answer["result"]["error"].as_str() {
        return Err(error(
            3,
            answer["result"]["message"].as_str().unwrap_or(code),
        ));
    }
    if let Some(problem) = answer["error"].as_str() {
        return Err(error(3, problem));
    }
    if answer["success"] != true {
        return Err(CommandError::connection(
            "invalid coverage snapshot response",
        ));
    }
    let result = answer
        .get_mut("result")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| CommandError::connection("invalid coverage snapshot response"))?;
    let tasks = serde_json::from_value(result.remove("tasks").unwrap_or_default())
        .map_err(|_| CommandError::connection("invalid task rows in coverage snapshot"))?;
    Ok((tasks, result.remove("evidence").unwrap_or_default()))
}

fn coverage_status(payload: &Value) -> i32 {
    let mut rows = payload["rows"].as_array().into_iter().flatten();
    if rows.clone().any(|row| row["status"] == "invalid") {
        3
    } else if rows.any(|row| row["status"] == "missing") {
        2
    } else {
        0
    }
}

fn read(path: &Path) -> Result<Vec<u8>, CommandError> {
    fs::read(path).map_err(|problem| error(3, format!("{}: {problem}", path.display())))
}

fn error(code: i32, message: impl AsRef<str>) -> CommandError {
    CommandError {
        code,
        message: escape_terminal_text(message.as_ref()).into_owned(),
    }
}
