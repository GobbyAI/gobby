use std::fmt::Write;
use std::time::Duration;

use reqwest::Method;
use serde_json::{json, Value};

use super::click::{Click, ValueOption};
use super::operator::{escape_terminal_text, OperatorClient, OperatorOutput};
use super::operator_dispatch::OperatorContext;
use super::CommandError;

const GROUP: Click<'static> = Click {
    command: "merge",
    usage: "Usage: gobby merge [OPTIONS] COMMAND [ARGS]...\n",
};
const GROUP_HELP: &str = "\n  Manage merge operations with AI-powered conflict resolution.\n\nOptions:\n  --help  Show this message and exit.\n\nCommands:\n  abort    Abort the current merge operation.\n  apply    Apply resolved changes and complete the merge.\n  resolve  Resolve a specific file conflict.\n  start    Start a merge operation with AI-powered conflict resolution.\n  status   Show the status of current merge operation.\n";
const START_OPTIONS: &[ValueOption] = &[
    ValueOption {
        long: "--target",
        short: Some("-t"),
    },
    ValueOption {
        long: "--strategy",
        short: Some("-s"),
    },
];
const STRATEGY_OPTION: &[ValueOption] = &[ValueOption {
    long: "--strategy",
    short: Some("-s"),
}];
const SIMPLE_OPTIONS: &str =
    "\n\nOptions:\n  --json  Output as JSON\n  --help  Show this message and exit.\n";

pub(super) async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    let (verb, arguments) = match GROUP.subcommand(arguments, GROUP_HELP) {
        Ok(command) => command,
        Err(output) => return output,
    };
    let (positions, flags, values, help): (&[&str], &[&str], &[ValueOption], String) = match verb {
        "abort" => (&[], &["--json"], &[], format!("\n  Abort the current merge operation.\n\n  Examples:\n\n      gobby merge abort{SIMPLE_OPTIONS}")),
        "apply" => (&[], &["--json"], &[], format!("\n  Apply resolved changes and complete the merge.\n\n  Examples:\n\n      gobby merge apply{SIMPLE_OPTIONS}")),
        "resolve" => (&["FILE_PATH"], &["--json"], STRATEGY_OPTION, "\n  Resolve a specific file conflict.\n\n  Examples:\n\n      gobby merge resolve src/main.py\n\n      gobby merge resolve src/config.py --strategy human\n\nOptions:\n  -s, --strategy [ai|human]  Resolution strategy (default: ai)\n  --json                     Output as JSON\n  --help                     Show this message and exit.\n".into()),
        "start" => (&["SOURCE_BRANCH"], &["--json"], START_OPTIONS, "\n  Start a merge operation with AI-powered conflict resolution.\n\n  Examples:\n\n      gobby merge start feature/my-feature\n\n      gobby merge start feature/auth --target develop --strategy ai-only\n\nOptions:\n  -t, --target TEXT                 Target branch to merge into (default: main)\n  -s, --strategy [auto|ai-only|human]\n                                    Resolution strategy (default: auto)\n  --json                            Output as JSON\n  --help                            Show this message and exit.\n".into()),
        "status" => (&[], &["--json", "--verbose", "-v"], &[], "\n  Show the status of current merge operation.\n\n  Examples:\n\n      gobby merge status\n\nOptions:\n  -v, --verbose  Show detailed conflict information\n  --json         Output as JSON\n  --help         Show this message and exit.\n".into()),
        _ => return GROUP.unknown_command(verb),
    };
    let command = format!("merge {verb}");
    let argument = positions
        .first()
        .map_or(String::new(), |name| format!(" {name}"));
    let usage = format!("Usage: gobby {command} [OPTIONS]{argument}\n");
    let click = Click {
        command: &command,
        usage: &usage,
    };
    let parsed = match click.parse(arguments, flags, values) {
        Ok(parsed) => parsed,
        Err(output) => return output,
    };
    if parsed.has("--help") {
        return click.help(&help);
    }
    if let Err(output) = click.exact_positions(&parsed.positions, positions) {
        return output;
    }
    let strategies: &[&str] = match verb {
        "start" => &["auto", "ai-only", "human"],
        "resolve" => &["ai", "human"],
        _ => &[],
    };
    let strategy = parsed
        .value("--strategy")
        .or_else(|| strategies.first().copied());
    if let Some(strategy) = strategy.filter(|strategy| !strategies.contains(strategy)) {
        return click.usage_error(&format!(
            "Invalid value for '-s' / '--strategy': '{}' is not one of '{}'.",
            escape_terminal_text(strategy),
            strategies.join("', '")
        ));
    }
    let args = MergeArgs {
        verb,
        positional: parsed.positions.first().copied(),
        target: parsed.value("--target").unwrap_or("main"),
        strategy,
        json: parsed.has("--json"),
        verbose: parsed.has("--verbose") || parsed.has("-v"),
    };
    execute(context, &args)
        .await
        .unwrap_or_else(OperatorOutput::from_error)
}

struct MergeArgs<'a> {
    verb: &'a str,
    positional: Option<&'a str>,
    target: &'a str,
    strategy: Option<&'a str>,
    json: bool,
    verbose: bool,
}

async fn execute(
    context: &OperatorContext,
    args: &MergeArgs<'_>,
) -> Result<OperatorOutput, CommandError> {
    let cwd = context.cwd.canonicalize().map_err(|error| {
        CommandError::usage(format!("could not resolve the checkout path: {error}"))
    })?;
    let Some(root) = cwd
        .ancestors()
        .find(|parent| parent.join(".gobby/project.json").is_file())
    else {
        return Ok(output(
            1,
            String::new(),
            "Error: Not in a Gobby project. Run 'gobby init' first.\n".into(),
        ));
    };
    let project = gobby_core::project::read_project_id(root)
        .map_err(|_| CommandError::usage("could not read the local project ID"))?;
    let cwd = cwd
        .to_str()
        .ok_or_else(|| CommandError::usage("checkout path must be UTF-8"))?;
    let client = OperatorClient::for_local_listener(
        &context.daemon_url()?,
        &context.gobby_home,
        &context.bootstrap_path(),
    )?;
    if args.verb == "status" {
        let path = ["api", "source-control", "merge", "operator", "pending"];
        let reply = client
            .request(
                Method::GET,
                &path,
                &[("project_id", &project), ("cwd", cwd)],
                None,
                None,
            )
            .await?
            .into_json()?;
        return status(reply, args);
    }
    let path = ["api", "source-control", "merge", "operator", args.verb];
    let mut payload = json!({"project_id": project, "cwd": cwd});
    match args.verb {
        "start" => {
            payload["source_branch"] = json!(args.positional);
            payload["target_branch"] = json!(args.target);
            payload["strategy"] = json!(args.strategy);
        }
        "resolve" => {
            payload["file_path"] = json!(args.positional);
            payload["strategy"] = json!(args.strategy);
        }
        _ => {}
    }
    let deadline = if matches!(args.verb, "apply" | "abort" | "resolve") {
        Duration::from_secs(240)
    } else {
        Duration::from_secs(5)
    };
    let reply = client
        .request_with_deadline(Method::POST, &path, &[], None, Some(&payload), deadline)
        .await?
        .into_json()?;
    mutation(&reply, args)
}

fn status(reply: Value, args: &MergeArgs<'_>) -> Result<OperatorOutput, CommandError> {
    let rows = reply["resolutions"].as_array().ok_or_else(invalid_reply)?;
    if args.json {
        return OperatorOutput::json(&reply["resolutions"]);
    }
    if rows.is_empty() {
        return Ok(output(
            0,
            "No active merge operations found.\n".into(),
            String::new(),
        ));
    }
    let mut stdout = String::new();
    for row in rows {
        let id = field(row, "id")?;
        let source = field(row, "source_branch")?;
        let target = field(row, "target_branch")?;
        let state = field(row, "status")?;
        let conflicts = row["conflicts"].as_array().ok_or_else(invalid_reply)?;
        let pending = conflicts
            .iter()
            .filter(|conflict| conflict["status"] == "pending")
            .count();
        let resolved = conflicts
            .iter()
            .filter(|conflict| conflict["status"] == "resolved")
            .count();
        let _ = write!(
            stdout,
            "Merge: {id}\n  Source: {source} -> {target}\n  Status: {state}\n  Conflicts: {pending} pending, {resolved} resolved\n"
        );
        if args.verbose && !conflicts.is_empty() {
            stdout.push_str("  Files:\n");
            for conflict in conflicts {
                let file = field(conflict, "file_path")?;
                let state = field(conflict, "status")?;
                let icon = if state == "resolved" { "✓" } else { "○" };
                let _ = writeln!(stdout, "    {icon} {file} ({state})");
            }
        }
    }
    Ok(output(0, stdout, String::new()))
}

fn mutation(reply: &Value, args: &MergeArgs<'_>) -> Result<OperatorOutput, CommandError> {
    let path = escape_terminal_text(args.positional.unwrap_or_default());
    let mut stdout = String::new();
    if args.verb == "resolve"
        && args.strategy == Some("ai")
        && !args.json
        && reply["conflict_found"] == true
    {
        let _ = writeln!(stdout, "Resolving {path} with AI...");
    }
    if let Some(error) = reply["cli_error"].as_str() {
        return Ok(output(
            1,
            stdout,
            format!("{}\n", escape_terminal_text(error)),
        ));
    }
    let effect = reply.get("result").unwrap_or(reply);
    if let Some(error) = effect["error"].as_str() {
        if args.json && matches!(args.verb, "apply" | "abort") {
            let mut out = OperatorOutput::json(effect)?;
            out.exit = 1;
            return Ok(out);
        }
        let prefix = match args.verb {
            "start" => "Error starting merge",
            "resolve" => "Error resolving conflict",
            "apply" => "Error applying merge",
            _ => "Error aborting merge",
        };
        let notices = if reply["provider_unavailable"] == true {
            "No LLM service available for resolution\nNo LLM service available for resolution\n"
        } else {
            ""
        };
        return Ok(output(
            1,
            stdout,
            format!("{notices}{prefix}: {}\n", escape_terminal_text(error)),
        ));
    }
    if args.json {
        return OperatorOutput::json(match args.verb {
            "start" => &reply["resolution"],
            "resolve" => &reply["conflict"],
            _ => effect,
        });
    }
    match args.verb {
        "start" => {
            let id = field(&reply["resolution"], "id")?;
            let state = field(&reply["resolution"], "status")?;
            let target = escape_terminal_text(args.target);
            let strategy = args.strategy.unwrap_or("auto");
            let _ = write!(
                stdout,
                "Started merge: {id}\n  Source: {path}\n  Target: {target}\n  Strategy: {strategy}\n  Status: {state}\n"
            );
        }
        "resolve" => {
            if args.strategy == Some("human") {
                let _ = writeln!(stdout, "Human resolution required: {path}");
            } else {
                let _ = writeln!(stdout, "Resolved: {path}");
            }
        }
        "apply" => {
            let id = field(reply, "resolution_id")?;
            let files = effect["files_merged"].as_array().map_or(0, Vec::len);
            let _ = write!(stdout, "Applied merge: {id}\n  {files} file(s) merged\n");
            if let Some(commit) = effect["commit_sha"].as_str().filter(|sha| !sha.is_empty()) {
                let _ = writeln!(stdout, "  commit: {}", escape_terminal_text(commit));
            }
        }
        _ => {
            let id = field(reply, "resolution_id")?;
            let _ = writeln!(stdout, "Aborted merge: {id}");
        }
    }
    Ok(output(0, stdout, String::new()))
}

fn field<'a>(value: &'a Value, name: &str) -> Result<std::borrow::Cow<'a, str>, CommandError> {
    value[name]
        .as_str()
        .map(escape_terminal_text)
        .ok_or_else(invalid_reply)
}

fn invalid_reply() -> CommandError {
    CommandError::connection("invalid merge response")
}

fn output(exit: i32, stdout: String, stderr: String) -> OperatorOutput {
    OperatorOutput {
        exit,
        stdout,
        stderr,
    }
}
